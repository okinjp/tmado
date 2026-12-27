use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileMetadata, MoveOptions, OperationContext,
    StorageBackend, TransferOverwriteTarget, TransferSession, TransferWriteSession,
};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, ClientId, DeviceAuthorizationUrl, EndpointNotSet, EndpointSet, RedirectUrl, TokenUrl,
};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

async fn bounded_range_response(
    mut response: reqwest::Response,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>> {
    let status = response.status();
    let expected_length = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let value = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .context("Missing Content-Range in range response")?
            .to_str()?;
        let range = value
            .strip_prefix("bytes ")
            .and_then(|value| value.split_once('/'))
            .map(|(range, _)| range)
            .and_then(|range| range.split_once('-'))
            .context("Invalid Content-Range in range response")?;
        let start = range.0.parse::<u64>()?;
        let end = range.1.parse::<u64>()?;
        let count = end
            .checked_sub(start)
            .and_then(|n| n.checked_add(1))
            .context("Invalid Content-Range bounds")?;
        anyhow::ensure!(
            start == offset && count <= length,
            "Unexpected Content-Range in range response"
        );
        Some(count)
    } else {
        anyhow::ensure!(
            status == reqwest::StatusCode::OK && offset == 0,
            "Server did not honor the requested byte range"
        );
        None
    };
    if let Some(size) = response.content_length() {
        anyhow::ensure!(size <= length, "Range response exceeds requested length");
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let next = (data.len() as u64)
            .checked_add(chunk.len() as u64)
            .context("Range response length overflow")?;
        anyhow::ensure!(next <= length, "Range response exceeds requested length");
        data.extend_from_slice(&chunk);
    }
    if let Some(expected) = expected_length {
        anyhow::ensure!(
            data.len() as u64 == expected,
            "Range response length does not match Content-Range"
        );
    }
    Ok(data)
}

async fn operation_or_cancel<F, T>(ctx: &OperationContext, future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => anyhow::bail!("Operation cancelled"),
        result = future => result,
    }
}

const ONEDRIVE_UPLOAD_CHUNK_SIZE: usize = 4 * 320 * 1024;

#[derive(Deserialize)]
struct UploadSessionResponse {
    #[serde(rename = "uploadUrl")]
    upload_url: String,
}

#[derive(Clone, Debug)]
struct OneDriveItemRef {
    drive_id: String,
    item_id: String,
    e_tag: Option<String>,
    is_dir: bool,
    drive_type: String,
    metadata_url: String,
    name: String,
}

#[derive(Clone, Debug)]
struct OneDriveUploadTarget {
    drive_type: String,
    metadata_url: String,
    name: String,
    conflict_behavior: &'static str,
    e_tag: Option<String>,
}

struct OneDriveUploadParent {
    drive_id: String,
    parent_id: String,
    drive_type: String,
    metadata_url: String,
    name: String,
}

struct OneDriveTransferWriter {
    backend: OneDriveBackend,
    total_size: u64,
    offset: u64,
    buffer: Vec<u8>,
    upload_url: Option<String>,
    upload_target: Option<OneDriveUploadTarget>,
    empty_new: Option<(String, String, String)>,
    empty_overwrite: Option<OneDriveItemRef>,
    committed: bool,
}

impl OneDriveTransferWriter {
    async fn upload_buffer(&mut self, length: usize) -> Result<()> {
        let Some(upload_url) = self.upload_url.clone() else {
            bail!("OneDrive upload session is closed");
        };
        let start = self.offset;
        let end = start
            .checked_add(length as u64)
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| anyhow!("OneDrive upload range overflow"))?;
        if start.saturating_add(length as u64) > self.total_size {
            bail!("OneDrive upload exceeds declared file size");
        }
        let body: Vec<u8> = self.buffer.drain(..length).collect();
        let response = self
            .backend
            .client
            .put(&upload_url)
            .header(
                "Content-Range",
                format!("bytes {}-{}/{}", start, end, self.total_size),
            )
            .body(body)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            bail!("OneDrive upload failed: {} - {}", status, text);
        }
        let status = response.status();
        self.offset = self.offset.saturating_add(length as u64);
        // If the service ignored deferCommit and completed the upload on the
        // final range, do not send a redundant commit request.
        if self.offset >= self.total_size
            && matches!(
                status,
                reqwest::StatusCode::OK | reqwest::StatusCode::CREATED
            )
        {
            self.upload_url = None;
            self.committed = true;
        }
        Ok(())
    }

    /// Commit a deferred upload session only after every chunk and the
    /// coordinator's final source check have succeeded. Business/SharePoint
    /// drives use the documented zero-length POST; OneDrive Personal uses the
    /// metadata PUT with `@microsoft.graph.sourceUrl`.
    async fn commit_upload_session(&mut self) -> Result<()> {
        let Some(upload_url) = self.upload_url.clone() else {
            bail!("OneDrive upload session is closed");
        };
        let target = self
            .upload_target
            .clone()
            .ok_or_else(|| anyhow!("OneDrive upload target is missing"))?;
        let response = if target.drive_type.eq_ignore_ascii_case("personal") {
            let token = self.backend.get_valid_token().await?;
            let mut request = self
                .backend
                .client
                .put(&target.metadata_url)
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "name": target.name,
                    "@microsoft.graph.conflictBehavior": target.conflict_behavior,
                    "@microsoft.graph.sourceUrl": upload_url,
                }));
            if let Some(e_tag) = target.e_tag.as_deref() {
                request = request.header("if-match", e_tag);
            }
            request.send().await?
        } else {
            self.backend
                .client
                .post(&upload_url)
                .header("Content-Length", "0")
                .body(Vec::new())
                .send()
                .await?
        };
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            bail!("OneDrive upload commit failed: {} - {}", status, text);
        }
        self.upload_url = None;
        self.committed = true;
        Ok(())
    }

    async fn cancel_upload_session(&mut self) {
        if let Some(upload_url) = self.upload_url.take() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                self.backend.client.delete(upload_url).send(),
            )
            .await;
        }
    }
}

#[async_trait]
impl TransferWriteSession for OneDriveTransferWriter {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        if self.empty_new.is_some() || self.empty_overwrite.is_some() {
            if !data.is_empty() {
                bail!("OneDrive empty-file writer received data");
            }
            return Ok(());
        }
        if self.committed {
            bail!("OneDrive upload session is already committed");
        }
        if self
            .offset
            .saturating_add(self.buffer.len() as u64)
            .saturating_add(data.len() as u64)
            > self.total_size
        {
            bail!("OneDrive upload exceeds declared file size");
        }
        self.buffer.extend_from_slice(data);
        while self.buffer.len() >= ONEDRIVE_UPLOAD_CHUNK_SIZE && !self.committed {
            self.upload_buffer(ONEDRIVE_UPLOAD_CHUNK_SIZE).await?;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if self.committed {
            return Ok(());
        }
        if let Some((drive_id, parent_id, name)) = self.empty_new.clone() {
            let token = self.backend.get_valid_token().await?;
            let url = format!(
                "{}/drives/{}/items/{}/children",
                self.backend.base_url,
                OneDriveBackend::encode_component(&drive_id),
                OneDriveBackend::encode_component(&parent_id)
            );
            let response = self
                .backend
                .client
                .post(url)
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "name": name,
                    "file": {},
                    "@microsoft.graph.conflictBehavior": "fail"
                }))
                .send()
                .await?;
            OneDriveBackend::ensure_success(response, "create empty file").await?;
            self.committed = true;
            return Ok(());
        }
        if let Some(item) = self.empty_overwrite.clone() {
            let token = self.backend.get_valid_token().await?;
            let url = self
                .backend
                .item_by_id_content_url(&item.drive_id, &item.item_id);
            let mut request = self
                .backend
                .client
                .put(url)
                .bearer_auth(token)
                .body(Vec::new());
            if let Some(e_tag) = item.e_tag.as_deref() {
                request = request.header("if-match", e_tag);
            }
            let response = request.send().await?;
            OneDriveBackend::ensure_success(response, "overwrite empty file").await?;
            self.committed = true;
            return Ok(());
        }
        if self.offset.saturating_add(self.buffer.len() as u64) != self.total_size {
            bail!(
                "OneDrive upload size mismatch: wrote {} bytes, expected {}",
                self.offset.saturating_add(self.buffer.len() as u64),
                self.total_size
            );
        }
        if !self.buffer.is_empty() {
            let remaining = self.buffer.len();
            self.upload_buffer(remaining).await?;
        }
        if self.offset != self.total_size {
            bail!(
                "OneDrive upload size mismatch: uploaded {} bytes, expected {}",
                self.offset,
                self.total_size
            );
        }
        self.commit_upload_session().await?;
        Ok(())
    }

    async fn abort(&mut self) {
        self.buffer.clear();
        self.cancel_upload_session().await;
        self.upload_target = None;
        self.empty_new = None;
        self.empty_overwrite = None;
    }
}

struct OneDriveOverwriteTarget {
    backend: OneDriveBackend,
    path: PathBuf,
    item: OneDriveItemRef,
}

#[async_trait]
impl TransferOverwriteTarget for OneDriveOverwriteTarget {
    async fn begin(self: Box<Self>) -> Result<Box<dyn TransferWriteSession>> {
        bail!("OneDrive overwrite requires a known file size")
    }

    async fn begin_sized(self: Box<Self>, size: u64) -> Result<Box<dyn TransferWriteSession>> {
        self.backend
            .begin_write_internal(&self.path, size, Some(self.item), &CancellationToken::new())
            .await
    }
}

struct OneDriveTransferSession {
    backend: OneDriveBackend,
}

#[async_trait]
impl TransferSession for OneDriveTransferSession {
    async fn read_range(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            bail!("Operation cancelled");
        }
        let backend = self.backend.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Operation cancelled"),
            result = backend.read_range(path, offset, length) => result,
        }
    }

    async fn begin_write(
        &mut self,
        path: &PathBuf,
        size: u64,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        self.backend
            .begin_write_internal(path, size, None, cancel)
            .await
    }

    async fn close(&mut self) {}
}

pub type OneDriveAuthClient = oauth2::basic::BasicClient<
    EndpointSet,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenData {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expiry: Option<chrono::DateTime<chrono::Utc>>,
}

pub fn default_token_path() -> Option<PathBuf> {
    crate::core::paths::token_path()
}

pub fn existing_token_path() -> Option<PathBuf> {
    crate::core::paths::existing_token_path()
}

pub fn save_token(path: &std::path::Path, token: &TokenData) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create OneDrive token directory {}",
                parent.display()
            )
        })?;
    }
    let content = format!("{}\n", serde_json::to_string_pretty(token)?);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("onedrive_token.json");
        let sequence = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = path.with_file_name(format!(
            ".{}.tmp.{}.{}",
            file_name,
            std::process::id(),
            sequence
        ));
        let _ = std::fs::remove_file(&tmp_path);
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| {
                    format!(
                        "Failed to create temporary OneDrive token file {}",
                        tmp_path.display()
                    )
                })?;
            file.write_all(content.as_bytes()).with_context(|| {
                format!("Failed to write OneDrive token to {}", tmp_path.display())
            })?;
            file.flush().with_context(|| {
                format!("Failed to write OneDrive token to {}", tmp_path.display())
            })?;
            file.sync_all().with_context(|| {
                format!("Failed to sync OneDrive token to {}", tmp_path.display())
            })?;
            drop(file);
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!(
                        "Failed to set permissions on OneDrive token {}",
                        tmp_path.display()
                    )
                })?;
            std::fs::rename(&tmp_path, path).with_context(|| {
                format!(
                    "Failed to move OneDrive token into place at {}",
                    path.display()
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        result?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)
            .with_context(|| format!("Failed to write OneDrive token to {}", path.display()))?;
    }
    Ok(())
}

pub fn load_token(path: &std::path::Path) -> Result<TokenData> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read OneDrive token {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("Failed to parse OneDrive token {}", path.display()))
}

#[derive(Clone, Debug)]
struct SiteEntry {
    id: String,
    display_name: String,
    slug: String,
    modified: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
struct DriveEntry {
    id: String,
    display_name: String,
    slug: String,
    drive_type: String,
    modified: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
struct SharedEntry {
    drive_id: String,
    item_id: String,
    name: String,
    slug: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<DateTime<Utc>>,
    hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DriveRef {
    Me,
    Id(String),
}

#[derive(Clone, Debug)]
enum ResolvedPath {
    Root,
    SitesRoot,
    OneDrive {
        rel: PathBuf,
    },
    SharedRoot,
    Shared {
        entry: SharedEntry,
    },
    SiteRoot {
        site: SiteEntry,
    },
    Drive {
        drive: DriveRef,
        site: Option<SiteEntry>,
        rel: PathBuf,
    },
}

enum ItemTarget {
    Drive { drive: DriveRef, rel: PathBuf },
    Shared { entry: SharedEntry },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshFailureKind {
    Transient,
    Auth,
}

#[derive(Clone, Debug)]
struct RefreshFailure {
    kind: RefreshFailureKind,
    retry_at: Option<Instant>,
    message: String,
}

#[derive(Debug)]
pub(crate) struct OneDriveTokenError {
    message: String,
}

impl fmt::Display for OneDriveTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OneDriveTokenError {}

pub(crate) fn is_suppressed_token_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<OneDriveTokenError>().is_some()
}

#[derive(Deserialize)]
struct RefreshTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

struct OneDriveTokenStore {
    auth_client: OneDriveAuthClient,
    token_path: Option<PathBuf>,
    http_client: Client,
    token_data: RwLock<TokenData>,
    file_bytes: Mutex<Option<Vec<u8>>>,
    failure: Mutex<Option<RefreshFailure>>,
    in_flight: Mutex<Option<watch::Receiver<u64>>>,
    backoff_secs: Mutex<u64>,
}

static TOKEN_STORE_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<OneDriveTokenStore>>>> =
    OnceLock::new();

fn token_store_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

fn shared_token_store(
    token_data: TokenData,
    auth_client: OneDriveAuthClient,
    token_path: Option<PathBuf>,
    backoff_secs: u64,
) -> Arc<OneDriveTokenStore> {
    let Some(path) = token_path.as_ref() else {
        return Arc::new(OneDriveTokenStore::new(
            token_data,
            auth_client,
            None,
            backoff_secs,
        ));
    };
    let key = token_store_key(path);
    let registry = TOKEN_STORE_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut stores = registry.lock().unwrap();
    if let Some(store) = stores.get(&key).cloned() {
        store.set_backoff_secs(backoff_secs);
        return store;
    }
    let store = Arc::new(OneDriveTokenStore::new(
        token_data,
        auth_client,
        token_path,
        backoff_secs,
    ));
    stores.insert(key, Arc::clone(&store));
    store
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    if let Ok(deadline) = chrono::DateTime::parse_from_rfc2822(value) {
        let remaining = deadline
            .with_timezone(&Utc)
            .signed_duration_since(Utc::now());
        if remaining <= chrono::Duration::zero() {
            return Some(Duration::ZERO);
        }
        return remaining.to_std().ok();
    }
    None
}

fn classify_refresh_failure(
    status: reqwest::StatusCode,
    error_code: Option<&str>,
) -> RefreshFailureKind {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return RefreshFailureKind::Transient;
    }
    match error_code {
        Some("server_error") | Some("temporarily_unavailable") => RefreshFailureKind::Transient,
        _ => RefreshFailureKind::Auth,
    }
}

impl OneDriveTokenStore {
    fn new(
        token_data: TokenData,
        auth_client: OneDriveAuthClient,
        token_path: Option<PathBuf>,
        backoff_secs: u64,
    ) -> Self {
        let file_bytes = token_path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok());
        let http_client = auth::oauth_http_client().unwrap_or_else(|_| Client::new());
        Self {
            auth_client,
            token_path,
            http_client,
            token_data: RwLock::new(token_data),
            file_bytes: Mutex::new(file_bytes),
            failure: Mutex::new(None),
            in_flight: Mutex::new(None),
            backoff_secs: Mutex::new(backoff_secs),
        }
    }

    fn set_backoff_secs(&self, backoff_secs: u64) {
        *self.backoff_secs.lock().unwrap() = backoff_secs;
    }

    fn apply_external_token_bytes(&self, bytes: Vec<u8>) -> bool {
        let parsed = serde_json::from_slice::<TokenData>(&bytes);
        match parsed {
            Ok(data) => {
                *self.token_data.write().unwrap() = data;
                *self.failure.lock().unwrap() = None;
                *self.file_bytes.lock().unwrap() = Some(bytes);
                true
            }
            Err(error) => {
                log::warn!(
                    "Failed to parse updated OneDrive token file {:?}: {}",
                    self.token_path,
                    error
                );
                *self.file_bytes.lock().unwrap() = Some(bytes);
                false
            }
        }
    }

    fn sync_external_token_file(&self) -> bool {
        let Some(path) = self.token_path.as_ref() else {
            return false;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let unchanged = self
            .file_bytes
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|current| current == bytes.as_slice());
        if unchanged {
            return false;
        }
        self.apply_external_token_bytes(bytes);
        true
    }

    fn external_file_changed_since(&self, before: &Option<Vec<u8>>) -> bool {
        let Some(path) = self.token_path.as_ref() else {
            return false;
        };
        let current = std::fs::read(path).ok();
        if &current == before {
            return false;
        }
        if let Some(bytes) = current {
            self.apply_external_token_bytes(bytes);
        } else {
            *self.file_bytes.lock().unwrap() = None;
        }
        true
    }

    fn record_failure(
        &self,
        kind: RefreshFailureKind,
        retry_after: Option<Duration>,
        message: String,
    ) {
        let retry_at = match kind {
            RefreshFailureKind::Auth => None,
            RefreshFailureKind::Transient => Some(
                Instant::now()
                    + retry_after
                        .unwrap_or_else(|| Duration::from_secs(*self.backoff_secs.lock().unwrap())),
            ),
        };
        *self.failure.lock().unwrap() = Some(RefreshFailure {
            kind,
            retry_at,
            message,
        });
    }

    async fn refresh_token_task(self: Arc<Self>, refresh_token: String) {
        let before = self
            .token_path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok());
        let token_url = self.auth_client.token_uri().url().clone();
        let client_id = self.auth_client.client_id().as_str().to_string();
        let sent = self
            .http_client
            .post(token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", client_id.as_str()),
            ])
            .send()
            .await;
        if self.external_file_changed_since(&before) {
            return;
        }
        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                self.record_failure(
                    RefreshFailureKind::Transient,
                    None,
                    format!("Failed to refresh token: {}", error),
                );
                return;
            }
        };
        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let parsed: Option<serde_json::Value> = serde_json::from_str(&body).ok();
            let error_code = parsed
                .as_ref()
                .and_then(|value| value.get("error"))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let kind = classify_refresh_failure(status, error_code.as_deref());
            let mut message = format!("Failed to refresh token: {}", status);
            if let Some(code) = error_code.as_deref() {
                message.push(' ');
                message.push_str(code);
            }
            if let Some(description) = parsed
                .as_ref()
                .and_then(|value| value.get("error_description"))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
            {
                message.push_str(": ");
                message.push_str(description);
            } else if !parsed.is_some() && !body.trim().is_empty() {
                message.push_str(": ");
                message.push_str(body.trim());
            }
            self.record_failure(kind, retry_after, message);
            return;
        }
        let parsed: RefreshTokenResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.record_failure(
                    RefreshFailureKind::Transient,
                    None,
                    format!("Failed to parse token refresh response: {}", error),
                );
                return;
            }
        };
        let new_expiry = parsed
            .expires_in
            .and_then(|seconds| chrono::Duration::from_std(Duration::from_secs(seconds)).ok())
            .map(|duration| Utc::now() + duration);
        let old_refresh = self.token_data.read().unwrap().refresh_token.clone();
        let new_data = TokenData {
            access_token: parsed.access_token,
            refresh_token: parsed.refresh_token.or(old_refresh),
            expiry: new_expiry,
        };
        *self.token_data.write().unwrap() = new_data.clone();
        *self.failure.lock().unwrap() = None;
        if let Some(path) = self.token_path.as_ref() {
            match save_token(path, &new_data) {
                Ok(()) => {
                    *self.file_bytes.lock().unwrap() = std::fs::read(path).ok();
                }
                Err(error) => {
                    log::warn!(
                        "Failed to save refreshed OneDrive token to {:?}: {}",
                        path,
                        error
                    );
                }
            }
        }
    }

    async fn get_valid_token(self: &Arc<Self>) -> Result<String> {
        loop {
            self.sync_external_token_file();
            let (access_token, refresh_token, expiry) = {
                let data = self.token_data.read().unwrap();
                (
                    data.access_token.clone(),
                    data.refresh_token.clone(),
                    data.expiry,
                )
            };
            let Some(expiry) = expiry else {
                return Ok(access_token);
            };
            let now = Utc::now();
            if expiry > now + chrono::Duration::minutes(5) {
                return Ok(access_token);
            }
            let failure = self.failure.lock().unwrap().clone();
            if let Some(failure) = failure {
                let suppressed = match failure.kind {
                    RefreshFailureKind::Auth => true,
                    RefreshFailureKind::Transient => {
                        failure.retry_at.is_some_and(|at| Instant::now() < at)
                    }
                };
                if suppressed {
                    // Auth failures are suppressed until the token file changes,
                    // but a still-valid access token can continue to be used.
                    if failure.kind == RefreshFailureKind::Auth && expiry > now {
                        return Ok(access_token);
                    }
                    return Err(anyhow::Error::new(OneDriveTokenError {
                        message: failure.message,
                    }));
                }
                *self.failure.lock().unwrap() = None;
            }
            let Some(refresh_token) = refresh_token else {
                anyhow::bail!("OneDrive access token expired and no refresh token is available");
            };
            let rx = {
                let mut in_flight = self.in_flight.lock().unwrap();
                if let Some(rx) = in_flight.as_ref() {
                    rx.clone()
                } else {
                    let (tx, rx) = watch::channel(0u64);
                    *in_flight = Some(rx.clone());
                    let store = Arc::clone(self);
                    tokio::spawn(async move {
                        let worker = Arc::clone(&store);
                        worker.refresh_token_task(refresh_token).await;
                        store.in_flight.lock().unwrap().take();
                        let _ = tx.send(1);
                    });
                    rx
                }
            };
            let mut rx = rx;
            if rx.changed().await.is_err() {
                *self.in_flight.lock().unwrap() = None;
                anyhow::bail!("OneDrive token refresh task stopped unexpectedly");
            }
        }
    }
}

#[derive(Clone)]
pub struct OneDriveBackend {
    client: Client,
    token_store: Arc<OneDriveTokenStore>,
    base_url: String,
    sites: Arc<RwLock<Vec<SiteEntry>>>,
    site_drives: Arc<RwLock<HashMap<String, Vec<DriveEntry>>>>,
    shared_refs: Arc<RwLock<HashMap<String, SharedEntry>>>,
    me_drive_id: Arc<RwLock<Option<String>>>,
    me_drive_type: Arc<RwLock<Option<String>>>,
}

impl OneDriveBackend {
    pub fn new(
        token_data: TokenData,
        auth_client: OneDriveAuthClient,
        token_path: Option<PathBuf>,
    ) -> Self {
        Self {
            client: Client::new(),
            token_store: shared_token_store(token_data, auth_client, token_path, 30),
            base_url: "https://graph.microsoft.com/v1.0".to_string(),
            sites: Arc::new(RwLock::new(Vec::new())),
            site_drives: Arc::new(RwLock::new(HashMap::new())),
            shared_refs: Arc::new(RwLock::new(HashMap::new())),
            me_drive_id: Arc::new(RwLock::new(None)),
            me_drive_type: Arc::new(RwLock::new(None)),
        }
    }

    pub fn with_refresh_backoff_secs(self, backoff_secs: u64) -> Self {
        self.token_store.set_backoff_secs(backoff_secs);
        self
    }

    #[cfg(test)]
    pub fn with_base_url(mut self, url: String) -> Self {
        self.base_url = url;
        self
    }

    fn child_path(base: &Path, name: &str) -> PathBuf {
        if base.as_os_str().is_empty() || base == Path::new("/") {
            PathBuf::from(name)
        } else {
            base.join(name)
        }
    }

    async fn ensure_success(
        response: reqwest::Response,
        action: &str,
    ) -> Result<reqwest::Response> {
        if response.status().is_success() {
            Ok(response)
        } else {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("OneDrive {} failed: {} - {}", action, status, text)
        }
    }

    fn resolve_next_link(base_url: &str, next: &str) -> Result<String> {
        let base = reqwest::Url::parse(base_url)
            .with_context(|| format!("Invalid OneDrive base URL: {base_url}"))?;
        anyhow::ensure!(
            matches!(base.scheme(), "https" | "http") && base.host_str().is_some(),
            "Invalid OneDrive base URL: {base_url}"
        );
        let next = next.trim();
        anyhow::ensure!(!next.is_empty(), "Empty @odata.nextLink");
        let mut resolution_base = base.clone();
        if !resolution_base.path().ends_with('/') {
            let path = format!("{}/", resolution_base.path());
            resolution_base.set_path(&path);
        }
        let resolved = resolution_base
            .join(next)
            .with_context(|| format!("Invalid @odata.nextLink: {next}"))?;
        anyhow::ensure!(
            resolved.username().is_empty() && resolved.password().is_none(),
            "Rejected @odata.nextLink with embedded credentials"
        );
        anyhow::ensure!(
            resolved.scheme() == base.scheme(),
            "Rejected @odata.nextLink scheme: {}",
            resolved.scheme()
        );
        anyhow::ensure!(
            resolved.host_str() == base.host_str()
                && resolved.port_or_known_default() == base.port_or_known_default(),
            "Rejected @odata.nextLink for an untrusted origin: {}",
            resolved.origin().ascii_serialization()
        );
        Ok(resolved.to_string())
    }

    async fn fetch_pages<T: DeserializeOwned>(
        &self,
        token: &str,
        mut url: String,
        action: &str,
    ) -> Result<Vec<T>> {
        let mut out = Vec::new();
        loop {
            let response = self.client.get(&url).bearer_auth(token).send().await?;
            let response = Self::ensure_success(response, action).await?;
            let page: GraphListResponse<T> = response.json().await?;
            out.extend(page.value);
            match page.next_link {
                Some(next) if !next.trim().is_empty() => {
                    url = Self::resolve_next_link(&self.base_url, &next)?;
                }
                _ => break,
            }
        }
        Ok(out)
    }

    fn encode_component(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.as_bytes() {
            let ch = *byte;
            if ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'.' | b'_' | b'~') {
                encoded.push(ch as char);
            } else {
                encoded.push_str(&format!("%{:02X}", ch));
            }
        }
        encoded
    }

    fn encode_relative_path(rel: &Path) -> String {
        rel.components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => {
                    Some(Self::encode_component(&part.to_string_lossy()))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    fn drive_prefix(drive: &DriveRef) -> String {
        match drive {
            DriveRef::Me => "/me/drive".to_string(),
            DriveRef::Id(id) => format!("/drives/{}", Self::encode_component(id)),
        }
    }

    fn drive_item_url(&self, drive: &DriveRef, rel: &Path) -> String {
        let prefix = format!("{}{}", self.base_url, Self::drive_prefix(drive));
        let encoded = Self::encode_relative_path(rel);
        if encoded.is_empty() {
            format!("{}/root", prefix)
        } else {
            format!("{}/root:/{}", prefix, encoded)
        }
    }

    fn drive_children_url(&self, drive: &DriveRef, rel: &Path) -> String {
        let prefix = format!("{}{}", self.base_url, Self::drive_prefix(drive));
        let encoded = Self::encode_relative_path(rel);
        if encoded.is_empty() {
            format!("{}/root/children", prefix)
        } else {
            format!("{}/root:/{}:/children", prefix, encoded)
        }
    }

    fn drive_content_url(&self, drive: &DriveRef, rel: &Path) -> String {
        if rel.as_os_str().is_empty() {
            format!("{}/content", self.drive_item_url(drive, rel))
        } else {
            format!("{}:/content", self.drive_item_url(drive, rel))
        }
    }

    fn item_by_id_url(&self, drive_id: &str, item_id: &str) -> String {
        format!(
            "{}/drives/{}/items/{}",
            self.base_url,
            Self::encode_component(drive_id),
            Self::encode_component(item_id)
        )
    }

    fn item_by_id_content_url(&self, drive_id: &str, item_id: &str) -> String {
        format!("{}/content", self.item_by_id_url(drive_id, item_id))
    }

    fn item_by_id_children_url(&self, drive_id: &str, item_id: &str) -> String {
        format!("{}/children", self.item_by_id_url(drive_id, item_id))
    }

    fn path_parts(path: &Path) -> Vec<String> {
        path.to_string_lossy()
            .trim_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|part| part.to_string())
            .collect()
    }

    fn join_parts(parts: &[String]) -> PathBuf {
        let mut path = PathBuf::new();
        for part in parts {
            path.push(part);
        }
        path
    }

    fn slugify(input: &str, fallback: &str) -> String {
        let mut out = String::new();
        let mut last_dash = false;
        for ch in input.trim().chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
                last_dash = false;
            } else if matches!(ch, '.' | '_') && !out.is_empty() {
                out.push(ch);
                last_dash = false;
            } else if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        }
        let trimmed = out.trim_matches('-').trim_matches('.').to_string();
        if trimmed.is_empty() {
            fallback.to_string()
        } else {
            trimmed
        }
    }

    fn assign_slugs(mut items: Vec<(String, String)>) -> Vec<(String, String, String)> {
        items.sort_by(|a, b| {
            a.1.to_lowercase()
                .cmp(&b.1.to_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        });
        let mut used = HashSet::new();
        let mut out = Vec::with_capacity(items.len());
        for (id, display) in items {
            let base = Self::slugify(&display, "item");
            let mut slug = base.clone();
            let mut suffix = 2usize;
            while !used.insert(slug.clone()) {
                slug = format!("{}-{}", base, suffix);
                suffix += 1;
            }
            out.push((id, display, slug));
        }
        out
    }

    fn is_permission_error(error: &anyhow::Error) -> bool {
        let text = format!("{:#}", error).to_lowercase();
        text.contains("403") || text.contains("accessdenied") || text.contains("access denied")
    }

    async fn fetch_me_drive(&self, token: &str) -> Result<GraphDrive> {
        let url = format!("{}/me/drive", self.base_url);
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "get OneDrive").await?;
        let drive: GraphDrive = response.json().await?;
        if let Some(id) = drive.id.as_ref().filter(|id| !id.is_empty()) {
            *self.me_drive_id.write().unwrap() = Some(id.clone());
        }
        if let Some(kind) = drive.drive_type.as_ref().filter(|kind| !kind.is_empty()) {
            *self.me_drive_type.write().unwrap() = Some(kind.clone());
        }
        Ok(drive)
    }

    async fn fetch_sites(&self, token: &str) -> Result<Vec<SiteEntry>> {
        let url = format!("{}/sites?search=*", self.base_url);
        let raw: Vec<GraphSite> = self.fetch_pages(token, url, "list sites").await?;
        let candidates: Vec<GraphSite> = raw
            .into_iter()
            .filter(|site| {
                !site.is_personal_site.unwrap_or(false)
                    && !site.web_url.as_deref().unwrap_or("").contains("/personal/")
            })
            .collect();
        let mut info = HashMap::new();
        let mut names = Vec::new();
        for site in candidates {
            let display = site
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .or_else(|| site.name.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Site".to_string());
            info.insert(
                site.id.clone(),
                (display.clone(), site.last_modified_date_time),
            );
            names.push((site.id, display));
        }
        let entries = Self::assign_slugs(names)
            .into_iter()
            .map(|(id, display_name, slug)| {
                let modified = info.get(&id).and_then(|(_, modified)| *modified);
                SiteEntry {
                    id,
                    display_name,
                    slug,
                    modified,
                }
            })
            .collect::<Vec<_>>();
        *self.sites.write().unwrap() = entries.clone();
        Ok(entries)
    }

    async fn fetch_site_drives(&self, token: &str, site_id: &str) -> Result<Vec<DriveEntry>> {
        let url = format!(
            "{}/sites/{}/drives",
            self.base_url,
            Self::encode_component(site_id)
        );
        let raw: Vec<GraphDrive> = self.fetch_pages(token, url, "list site drives").await?;
        let candidates: Vec<GraphDrive> = raw
            .into_iter()
            .filter(|drive| {
                drive
                    .drive_type
                    .as_deref()
                    .map(|kind| kind.eq_ignore_ascii_case("documentLibrary"))
                    .unwrap_or(true)
            })
            .collect();
        let mut info = HashMap::new();
        let mut names = Vec::new();
        for drive in candidates {
            let Some(id) = drive.id.clone().filter(|id| !id.is_empty()) else {
                continue;
            };
            let display = if drive.name.trim().is_empty() {
                "Library".to_string()
            } else {
                drive.name.clone()
            };
            info.insert(
                id.clone(),
                (
                    display.clone(),
                    drive
                        .drive_type
                        .clone()
                        .unwrap_or_else(|| "documentLibrary".to_string()),
                    drive.last_modified_date_time,
                ),
            );
            names.push((id, display));
        }
        let entries = Self::assign_slugs(names)
            .into_iter()
            .map(|(id, display_name, slug)| {
                let (_, drive_type, modified) = info.get(&id).cloned().unwrap_or_default();
                DriveEntry {
                    id,
                    display_name,
                    slug,
                    drive_type,
                    modified,
                }
            })
            .collect::<Vec<_>>();
        self.site_drives
            .write()
            .unwrap()
            .insert(site_id.to_string(), entries.clone());
        Ok(entries)
    }

    async fn resolve_site(&self, token: &str, slug: &str) -> Result<SiteEntry> {
        self.fetch_sites(token).await?;
        if let Some(site) = self
            .sites
            .read()
            .unwrap()
            .iter()
            .find(|site| site.slug == slug)
            .cloned()
        {
            return Ok(site);
        }
        anyhow::bail!("SharePoint site not found: {}", slug)
    }

    async fn resolve_site_drive(
        &self,
        token: &str,
        site: &SiteEntry,
        slug: &str,
    ) -> Result<DriveEntry> {
        let drives = self.fetch_site_drives(token, &site.id).await?;
        drives
            .into_iter()
            .find(|drive| drive.slug == slug)
            .ok_or_else(|| anyhow::anyhow!("SharePoint library not found: {}", slug))
    }

    async fn fetch_shared_entries(
        &self,
        token: &str,
        parent: Option<&SharedEntry>,
        parent_path: &Path,
    ) -> Result<Vec<SharedEntry>> {
        let raw: Vec<GraphItem> = if let Some(parent) = parent {
            let url = self.item_by_id_children_url(&parent.drive_id, &parent.item_id);
            self.fetch_pages(token, url, "list shared folder").await?
        } else {
            let url = format!("{}/me/drive/sharedWithMe", self.base_url);
            self.fetch_pages(token, url, "list shared files").await?
        };

        let mut candidates: Vec<(
            String,
            String,
            String,
            String,
            bool,
            u64,
            Option<DateTime<Utc>>,
            Option<String>,
        )> = Vec::new();
        for item in raw {
            let (drive_id, item_id, name, is_dir, size, modified, hash) =
                if let Some(parent) = parent {
                    (
                        parent.drive_id.clone(),
                        item.id.clone(),
                        item.name.clone(),
                        item.folder.is_some(),
                        item.size,
                        item.last_modified_date_time,
                        item.file
                            .as_ref()
                            .and_then(|file| file.hashes.sha1_hash.clone()),
                    )
                } else if let Some(remote) = &item.remote_item {
                    let drive_id = remote
                        .parent_reference
                        .as_ref()
                        .and_then(|reference| reference.drive_id.clone())
                        .unwrap_or_default();
                    let item_id = if remote.id.is_empty() {
                        item.id.clone()
                    } else {
                        remote.id.clone()
                    };
                    let name = remote
                        .name
                        .clone()
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| item.name.clone());
                    let is_dir = remote.folder.is_some() || item.folder.is_some();
                    let size = remote.size.unwrap_or(item.size);
                    let modified = remote
                        .last_modified_date_time
                        .or(item.last_modified_date_time);
                    let hash = remote
                        .file
                        .as_ref()
                        .or(item.file.as_ref())
                        .and_then(|file| file.hashes.sha1_hash.clone());
                    (drive_id, item_id, name, is_dir, size, modified, hash)
                } else {
                    continue;
                };
            if drive_id.is_empty() || item_id.is_empty() || name.is_empty() {
                continue;
            }
            candidates.push((
                drive_id,
                item_id,
                name.clone(),
                name,
                is_dir,
                size,
                modified,
                hash,
            ));
        }

        let slug_inputs = candidates
            .iter()
            .map(|item| (item.1.clone(), item.3.clone()))
            .collect::<Vec<_>>();
        let slugged = Self::assign_slugs(slug_inputs);
        let mut by_id: HashMap<
            String,
            (
                String,
                String,
                String,
                String,
                bool,
                u64,
                Option<DateTime<Utc>>,
                Option<String>,
            ),
        > = HashMap::new();
        for item in candidates {
            by_id.insert(item.1.clone(), item);
        }
        let mut entries = Vec::new();
        for (id, _display, slug) in slugged {
            let Some((drive_id, item_id, name, _display, is_dir, size, modified, hash)) =
                by_id.remove(&id)
            else {
                continue;
            };
            let path = parent_path.join(&slug);
            let entry = SharedEntry {
                drive_id,
                item_id,
                name,
                slug,
                path: path.clone(),
                is_dir,
                size,
                modified,
                hash,
            };
            self.shared_refs
                .write()
                .unwrap()
                .insert(path.to_string_lossy().to_string(), entry.clone());
            entries.push(entry);
        }
        entries.sort_by_key(|entry| entry.name.to_lowercase());
        Ok(entries)
    }

    async fn resolve_shared(&self, token: &str, parts: &[String]) -> Result<SharedEntry> {
        let full_key = format!("/shared/{}", parts.join("/"));
        if let Some(entry) = self.shared_refs.read().unwrap().get(&full_key).cloned() {
            return Ok(entry);
        }
        let top = self
            .fetch_shared_entries(token, None, Path::new("/shared"))
            .await?;
        let mut current = top
            .into_iter()
            .find(|entry| entry.slug == parts[0])
            .ok_or_else(|| anyhow::anyhow!("Shared item not found: {}", parts[0]))?;
        for part in parts.iter().skip(1) {
            if !current.is_dir {
                anyhow::bail!("Shared item is not a folder: {}", current.name);
            }
            let parent_path = current.path.clone();
            let children = self
                .fetch_shared_entries(token, Some(&current), &parent_path)
                .await?;
            current = children
                .into_iter()
                .find(|entry| entry.slug == *part)
                .ok_or_else(|| anyhow::anyhow!("Shared item not found: {}", part))?;
        }
        Ok(current)
    }

    async fn resolve_path(&self, token: &str, path: &Path) -> Result<ResolvedPath> {
        let parts = Self::path_parts(path);
        if parts.is_empty() {
            return Ok(ResolvedPath::Root);
        }
        match parts[0].as_str() {
            "onedrive" => Ok(ResolvedPath::OneDrive {
                rel: Self::join_parts(&parts[1..]),
            }),
            "shared" => {
                if parts.len() == 1 {
                    Ok(ResolvedPath::SharedRoot)
                } else {
                    let entry = self.resolve_shared(token, &parts[1..]).await?;
                    Ok(ResolvedPath::Shared { entry })
                }
            }
            "sites" => {
                if parts.len() == 1 {
                    return Ok(ResolvedPath::SitesRoot);
                }
                let site = self.resolve_site(token, &parts[1]).await?;
                if parts.len() == 2 {
                    return Ok(ResolvedPath::SiteRoot { site });
                }
                let drive = self.resolve_site_drive(token, &site, &parts[2]).await?;
                Ok(ResolvedPath::Drive {
                    drive: DriveRef::Id(drive.id),
                    site: Some(site),
                    rel: Self::join_parts(&parts[3..]),
                })
            }
            _ => anyhow::bail!(
                "Invalid OneDrive path '{}'. Use od://, od://onedrive/..., od://sites/<site>/<library>/..., or od://shared/...",
                path.display()
            ),
        }
    }

    async fn resolve_drive_id(&self, token: &str, drive: &DriveRef) -> Result<String> {
        match drive {
            DriveRef::Id(id) => Ok(id.clone()),
            DriveRef::Me => {
                if let Some(id) = self.me_drive_id.read().unwrap().clone() {
                    return Ok(id);
                }
                let drive = self.fetch_me_drive(token).await?;
                drive
                    .id
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("OneDrive drive id is missing"))
            }
        }
    }

    async fn get_drive_item_id(&self, token: &str, drive: &DriveRef, rel: &Path) -> Result<String> {
        let url = self.drive_item_url(drive, rel);
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "get item").await?;
        let item: GraphItem = response.json().await?;
        if item.id.is_empty() {
            anyhow::bail!("OneDrive item id is missing: {}", rel.display());
        }
        Ok(item.id)
    }

    async fn resolve_existing_item(&self, token: &str, path: &Path) -> Result<(String, String)> {
        match self.resolve_path(token, path).await? {
            ResolvedPath::OneDrive { rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot operate on the OneDrive root folder");
                }
                let drive_id = self.resolve_drive_id(token, &DriveRef::Me).await?;
                let item_id = self.get_drive_item_id(token, &DriveRef::Me, &rel).await?;
                Ok((drive_id, item_id))
            }
            ResolvedPath::Drive { drive, rel, .. } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot operate on a document library root");
                }
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let item_id = self.get_drive_item_id(token, &drive, &rel).await?;
                Ok((drive_id, item_id))
            }
            ResolvedPath::Shared { entry } => Ok((entry.drive_id, entry.item_id)),
            _ => anyhow::bail!("Path is a virtual directory: {}", path.display()),
        }
    }

    async fn resolve_parent_item(&self, token: &str, parent: &Path) -> Result<(String, String)> {
        match self.resolve_path(token, parent).await? {
            ResolvedPath::OneDrive { rel } => {
                let drive_id = self.resolve_drive_id(token, &DriveRef::Me).await?;
                let item_id = self.get_drive_item_id(token, &DriveRef::Me, &rel).await?;
                Ok((drive_id, item_id))
            }
            ResolvedPath::Drive { drive, rel, .. } => {
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let item_id = self.get_drive_item_id(token, &drive, &rel).await?;
                Ok((drive_id, item_id))
            }
            ResolvedPath::Shared { entry } if entry.is_dir => Ok((entry.drive_id, entry.item_id)),
            _ => anyhow::bail!("Destination is not a folder: {}", parent.display()),
        }
    }

    async fn resolve_operation_target(&self, token: &str, path: &Path) -> Result<ItemTarget> {
        match self.resolve_path(token, path).await? {
            ResolvedPath::OneDrive { rel } => Ok(ItemTarget::Drive {
                drive: DriveRef::Me,
                rel,
            }),
            ResolvedPath::Drive { drive, rel, .. } => Ok(ItemTarget::Drive { drive, rel }),
            ResolvedPath::Shared { entry } => Ok(ItemTarget::Shared { entry }),
            _ => anyhow::bail!("Path is not a file or folder: {}", path.display()),
        }
    }

    fn metadata_from_item(
        path: PathBuf,
        display_name: Option<String>,
        item: &GraphItem,
    ) -> FileMetadata {
        FileMetadata {
            path,
            display_name,
            size: item.size,
            is_dir: item.folder.is_some(),
            is_symlink: false,
            modified: item.last_modified_date_time,
            hash: item
                .file
                .as_ref()
                .and_then(|file| file.hashes.sha1_hash.clone()),
        }
    }

    fn metadata_from_shared(entry: &SharedEntry) -> FileMetadata {
        FileMetadata {
            path: entry.path.clone(),
            display_name: Some(format!("{}[{}]", entry.slug, entry.name)),
            size: entry.size,
            is_dir: entry.is_dir,
            is_symlink: false,
            modified: entry.modified,
            hash: entry.hash.clone(),
        }
    }

    fn site_entry_metadata(site: &SiteEntry) -> FileMetadata {
        FileMetadata {
            path: PathBuf::from(format!("/sites/{}", site.slug)),
            display_name: Some(format!("{}[{}]", site.slug, site.display_name)),
            size: 0,
            is_dir: true,
            is_symlink: false,
            modified: site.modified,
            hash: None,
        }
    }

    fn site_drive_metadata(site: &SiteEntry, drive: &DriveEntry) -> FileMetadata {
        FileMetadata {
            path: PathBuf::from(format!("/sites/{}/{}", site.slug, drive.slug)),
            display_name: Some(format!("{}[{}]", drive.slug, drive.display_name)),
            size: 0,
            is_dir: true,
            is_symlink: false,
            modified: drive.modified,
            hash: None,
        }
    }

    async fn list_drive_children(
        &self,
        token: &str,
        drive: &DriveRef,
        rel: &Path,
        base_path: &Path,
    ) -> Result<Vec<FileMetadata>> {
        let url = self.drive_children_url(drive, rel);
        let items: Vec<GraphItem> = self.fetch_pages(token, url, "list directory").await?;
        Ok(items
            .into_iter()
            .map(|item| {
                let path = Self::child_path(base_path, &item.name);
                Self::metadata_from_item(path, None, &item)
            })
            .collect())
    }

    async fn get_drive_path_metadata(
        &self,
        token: &str,
        drive: &DriveRef,
        rel: &Path,
        path: &Path,
    ) -> Result<FileMetadata> {
        let url = self.drive_item_url(drive, rel);
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "get metadata").await?;
        let item: GraphItem = response.json().await?;
        Ok(Self::metadata_from_item(path.to_path_buf(), None, &item))
    }

    async fn create_dir_inner(&self, path: &Path, recursive: bool) -> Result<()> {
        let token = self.get_valid_token().await?;
        let target = match self.resolve_path(&token, path).await? {
            ResolvedPath::OneDrive { rel } => (DriveRef::Me, rel),
            ResolvedPath::Drive { drive, rel, .. } => (drive, rel),
            _ => anyhow::bail!(
                "Cannot create a directory at virtual path: {}",
                path.display()
            ),
        };
        let (drive, rel) = target;
        if rel.as_os_str().is_empty() {
            anyhow::bail!("Cannot create the drive root directory");
        }
        let components: Vec<String> = rel
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().to_string()),
                _ => None,
            })
            .collect();
        let mut targets = Vec::new();
        let mut current = PathBuf::new();
        for (idx, component) in components.iter().enumerate() {
            current.push(component);
            if recursive || idx + 1 == components.len() {
                targets.push(current.clone());
            }
        }
        if targets.is_empty() {
            targets.push(rel.clone());
        }
        for target_rel in targets {
            if recursive && target_rel != rel {
                let exists = self
                    .client
                    .get(self.drive_item_url(&drive, &target_rel))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .map(|response| response.status().is_success())
                    .unwrap_or(false);
                if exists {
                    continue;
                }
            }
            let name = target_rel
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .ok_or_else(|| anyhow::anyhow!("Invalid directory name"))?;
            let parent = target_rel
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let url = self.drive_children_url(&drive, &parent);
            let response = self
                .client
                .post(url)
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "name": name,
                    "folder": {},
                    "@microsoft.graph.conflictBehavior": "fail"
                }))
                .send()
                .await?;
            Self::ensure_success(response, "create directory").await?;
        }
        Ok(())
    }

    async fn delete_by_ref(&self, token: &str, drive_id: &str, item_id: &str) -> Result<()> {
        let response = self
            .client
            .delete(self.item_by_id_url(drive_id, item_id))
            .bearer_auth(token)
            .send()
            .await?;
        Self::ensure_success(response, "delete item").await?;
        Ok(())
    }

    async fn rename_item_by_id(
        &self,
        token: &str,
        drive_id: &str,
        item_id: &str,
        name: &str,
    ) -> Result<()> {
        let response = self
            .client
            .patch(self.item_by_id_url(drive_id, item_id))
            .bearer_auth(token)
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await?;
        Self::ensure_success(response, "rename item").await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn copy_or_move_committed(
        &self,
        token: &str,
        src: &Path,
        dest: &Path,
        destination_name: &str,
        src_drive_id: &str,
        src_item_id: &str,
        move_item: bool,
        ctx: &OperationContext,
    ) -> Result<Option<(String, String)>> {
        let parent = dest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let (dest_drive_id, parent_item_id) = self.resolve_parent_item(token, &parent).await?;
        ctx.check_cancel()?;

        if move_item && src_drive_id == dest_drive_id {
            let url = self.item_by_id_url(src_drive_id, src_item_id);
            operation_or_cancel(ctx, async {
                let response = self
                    .client
                    .patch(url)
                    .bearer_auth(token)
                    .json(&serde_json::json!({
                        "name": destination_name,
                        "parentReference": { "id": parent_item_id }
                    }))
                    .send()
                    .await?;
                Self::ensure_success(response, "move item").await
            })
            .await?;
            ctx.report(1, 1, format!("Moving {}", src.display()));
            return Ok(None);
        }

        let copy_url = format!("{}/copy", self.item_by_id_url(src_drive_id, src_item_id));
        let monitor = operation_or_cancel(ctx, async {
            let response = self
                .client
                .post(copy_url)
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "name": destination_name,
                    "parentReference": {
                        "driveId": dest_drive_id,
                        "id": parent_item_id
                    }
                }))
                .send()
                .await?;
            let monitor = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .map(|value| value.to_string());
            Self::ensure_success(response, "copy item").await?;
            Ok(monitor)
        })
        .await?;
        if let Some(monitor_url) = monitor {
            for attempt in 0..600u32 {
                ctx.check_cancel()?;
                let (status, body) = operation_or_cancel(ctx, async {
                    let status_resp = self
                        .client
                        .get(&monitor_url)
                        .bearer_auth(token)
                        .send()
                        .await?;
                    let status = status_resp.status();
                    let body = status_resp.text().await.unwrap_or_default();
                    Ok((status, body))
                })
                .await?;
                if !status.is_success() {
                    anyhow::bail!("OneDrive copy monitor failed: {} - {}", status, body);
                }
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
                    match json
                        .get("status")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                    {
                        "completed" => break,
                        "failed" => anyhow::bail!("OneDrive copy failed: {}", body),
                        _ => {}
                    }
                }
                if attempt == 599 {
                    anyhow::bail!("OneDrive copy did not complete in time");
                }
                tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => anyhow::bail!("Operation cancelled"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
        }
        ctx.check_cancel()?;
        if move_item && src_drive_id != dest_drive_id {
            Ok(Some((src_drive_id.to_string(), src_item_id.to_string())))
        } else {
            ctx.report(1, 1, format!("Copying {}", src.display()));
            Ok(None)
        }
    }

    async fn copy_or_move(
        &self,
        src: &Path,
        dest: &Path,
        move_item: bool,
        overwrite: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        if src == dest {
            return Ok(());
        }
        let token = self.get_valid_token().await?;
        let (_, destination_name) = Self::parent_and_name(dest)?;
        let (src_drive_id, src_item_id) = self.resolve_existing_item(&token, src).await?;

        let backup = if self.get_metadata(&dest.to_path_buf()).await.is_ok() {
            if !overwrite {
                anyhow::bail!("Destination already exists: {}", dest.display());
            }
            let (dest_drive_id, dest_item_id) = self.resolve_existing_item(&token, dest).await?;
            let backup_name = crate::core::backup_sibling_path(dest)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| anyhow::anyhow!("Invalid OneDrive backup name"))?;
            self.rename_item_by_id(&token, &dest_drive_id, &dest_item_id, &backup_name)
                .await
                .with_context(|| {
                    format!(
                        "Failed to preserve existing destination {} before overwrite",
                        dest.display()
                    )
                })?;
            Some((dest_drive_id, dest_item_id, backup_name))
        } else {
            None
        };

        let result = self
            .copy_or_move_committed(
                &token,
                src,
                dest,
                &destination_name,
                &src_drive_id,
                &src_item_id,
                move_item,
                ctx,
            )
            .await;
        match result {
            Ok(source_to_delete) => {
                if let Some((drive_id, item_id, backup_name)) = backup {
                    if let Err(error) = self.delete_by_ref(&token, &drive_id, &item_id).await {
                        log::warn!(
                            "Overwrite of {} succeeded, but failed to remove backup item {:?} in drive {}: {:#}",
                            dest.display(),
                            backup_name,
                            drive_id,
                            error
                        );
                    }
                }
                if let Some((source_drive_id, source_item_id)) = source_to_delete {
                    if let Err(error) = self
                        .delete_by_ref(&token, &source_drive_id, &source_item_id)
                        .await
                    {
                        anyhow::bail!(
                            "Copied to destination, but failed to remove source item: {:#}",
                            error
                        );
                    }
                    ctx.report(1, 1, format!("Moving {}", src.display()));
                }
                Ok(())
            }
            Err(error) => {
                if let Some((drive_id, item_id, backup_name)) = backup {
                    match self
                        .rename_item_by_id(&token, &drive_id, &item_id, &destination_name)
                        .await
                    {
                        Ok(()) => Err(error),
                        Err(restore_error) => Err(error.context(format!(
                            "Failed to restore previous destination; backup item {:?} remains in drive {}: {:#}",
                            backup_name, drive_id, restore_error
                        ))),
                    }
                } else {
                    Err(error)
                }
            }
        }
    }

    fn parent_and_name(path: &Path) -> Result<(PathBuf, String)> {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| anyhow::anyhow!("OneDrive path has no item name: {}", path.display()))?;
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        Ok((parent, name))
    }

    async fn fetch_drive_item(
        &self,
        token: &str,
        drive: &DriveRef,
        rel: &Path,
    ) -> Result<GraphItem> {
        let url = self.drive_item_url(drive, rel);
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "get item").await?;
        Ok(response.json().await?)
    }

    async fn resolve_me_drive_type(&self, token: &str) -> Result<String> {
        if let Some(kind) = self.me_drive_type.read().unwrap().clone() {
            return Ok(kind);
        }
        let drive = self.fetch_me_drive(token).await?;
        Ok(drive
            .drive_type
            .filter(|kind| !kind.is_empty())
            .unwrap_or_else(|| "business".to_string()))
    }

    async fn resolve_drive_type_by_id(&self, token: &str, drive_id: &str) -> Result<String> {
        for entries in self.site_drives.read().unwrap().values() {
            if let Some(entry) = entries.iter().find(|entry| entry.id == drive_id) {
                if !entry.drive_type.is_empty() {
                    return Ok(entry.drive_type.clone());
                }
            }
        }
        let url = format!(
            "{}/drives/{}?$select=driveType",
            self.base_url,
            Self::encode_component(drive_id)
        );
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "get drive").await?;
        let drive: GraphDrive = response.json().await?;
        Ok(drive
            .drive_type
            .filter(|kind| !kind.is_empty())
            .unwrap_or_else(|| "business".to_string()))
    }

    async fn resolve_drive_type(&self, token: &str, drive: &DriveRef) -> Result<String> {
        match drive {
            DriveRef::Me => self.resolve_me_drive_type(token).await,
            DriveRef::Id(id) => self.resolve_drive_type_by_id(token, id).await,
        }
    }

    async fn resolve_existing_item_ref(&self, token: &str, path: &Path) -> Result<OneDriveItemRef> {
        match self.resolve_path(token, path).await? {
            ResolvedPath::OneDrive { rel } => {
                if rel.as_os_str().is_empty() {
                    bail!("Cannot operate on the OneDrive root folder");
                }
                let drive = DriveRef::Me;
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let drive_type = self.resolve_me_drive_type(token).await?;
                let item = self.fetch_drive_item(token, &drive, &rel).await?;
                if item.id.is_empty() {
                    bail!("OneDrive item id is missing: {}", rel.display());
                }
                let name = rel
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                let metadata_url = self.drive_item_url(&drive, &rel);
                Ok(OneDriveItemRef {
                    drive_id,
                    item_id: item.id,
                    e_tag: item.e_tag,
                    is_dir: item.folder.is_some(),
                    drive_type,
                    metadata_url,
                    name,
                })
            }
            ResolvedPath::Drive { drive, rel, .. } => {
                if rel.as_os_str().is_empty() {
                    bail!("Cannot operate on a document library root");
                }
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let drive_type = self.resolve_drive_type(token, &drive).await?;
                let item = self.fetch_drive_item(token, &drive, &rel).await?;
                if item.id.is_empty() {
                    bail!("OneDrive item id is missing: {}", rel.display());
                }
                let name = rel
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                let metadata_url = self.drive_item_url(&drive, &rel);
                Ok(OneDriveItemRef {
                    drive_id,
                    item_id: item.id,
                    e_tag: item.e_tag,
                    is_dir: item.folder.is_some(),
                    drive_type,
                    metadata_url,
                    name,
                })
            }
            ResolvedPath::Shared { entry } => {
                let url = self.item_by_id_url(&entry.drive_id, &entry.item_id);
                let response = self
                    .client
                    .get(url.clone())
                    .bearer_auth(token)
                    .send()
                    .await?;
                let response = Self::ensure_success(response, "get item").await?;
                let item: GraphItem = response.json().await?;
                let drive_type = self
                    .resolve_drive_type_by_id(token, &entry.drive_id)
                    .await?;
                Ok(OneDriveItemRef {
                    drive_id: entry.drive_id,
                    item_id: entry.item_id,
                    e_tag: item.e_tag,
                    is_dir: entry.is_dir,
                    drive_type,
                    metadata_url: url,
                    name: entry.name,
                })
            }
            _ => bail!("Path is a virtual directory: {}", path.display()),
        }
    }

    async fn resolve_upload_parent(
        &self,
        token: &str,
        path: &Path,
    ) -> Result<OneDriveUploadParent> {
        let (_, name) = Self::parent_and_name(path)?;
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        match self.resolve_path(token, &parent).await? {
            ResolvedPath::OneDrive { rel } => {
                let drive = DriveRef::Me;
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let drive_type = self.resolve_me_drive_type(token).await?;
                let parent_item_id = self.get_drive_item_id(token, &drive, &rel).await?;
                let full_rel = Self::child_path(&rel, &name);
                let metadata_url = self.drive_item_url(&drive, &full_rel);
                Ok(OneDriveUploadParent {
                    drive_id,
                    parent_id: parent_item_id,
                    drive_type,
                    metadata_url,
                    name,
                })
            }
            ResolvedPath::Drive { drive, rel, .. } => {
                let drive_id = self.resolve_drive_id(token, &drive).await?;
                let drive_type = self.resolve_drive_type(token, &drive).await?;
                let parent_item_id = self.get_drive_item_id(token, &drive, &rel).await?;
                let full_rel = Self::child_path(&rel, &name);
                let metadata_url = self.drive_item_url(&drive, &full_rel);
                Ok(OneDriveUploadParent {
                    drive_id,
                    parent_id: parent_item_id,
                    drive_type,
                    metadata_url,
                    name,
                })
            }
            ResolvedPath::Shared { entry } if entry.is_dir => {
                let drive_type = self
                    .resolve_drive_type_by_id(token, &entry.drive_id)
                    .await?;
                let metadata_url = format!(
                    "{}:{}/{}",
                    self.item_by_id_url(&entry.drive_id, &entry.item_id),
                    "",
                    Self::encode_component(&name)
                );
                Ok(OneDriveUploadParent {
                    drive_id: entry.drive_id,
                    parent_id: entry.item_id,
                    drive_type,
                    metadata_url,
                    name,
                })
            }
            _ => bail!("Destination is not a folder: {}", parent.display()),
        }
    }

    async fn create_upload_session(
        &self,
        token: &str,
        url: &str,
        body: serde_json::Value,
        if_match: Option<&str>,
    ) -> Result<String> {
        let mut request = self.client.post(url).bearer_auth(token).json(&body);
        if let Some(e_tag) = if_match {
            request = request.header("if-match", e_tag);
        }
        let response = request.send().await?;
        let response = Self::ensure_success(response, "create upload session").await?;
        let session: UploadSessionResponse = response.json().await?;
        if session.upload_url.trim().is_empty() {
            bail!("OneDrive upload session returned no upload URL");
        }
        Ok(session.upload_url)
    }

    async fn cancel_upload_session_url(&self, upload_url: &str) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.client.delete(upload_url).send(),
        )
        .await;
    }

    async fn begin_write_internal(
        &self,
        path: &PathBuf,
        size: u64,
        overwrite: Option<OneDriveItemRef>,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        if cancel.is_cancelled() {
            bail!("Operation cancelled");
        }
        if let Some(item) = &overwrite {
            if item.is_dir {
                bail!("Cannot overwrite a directory: {}", path.display());
            }
        }
        if size == 0 {
            if let Some(item) = overwrite {
                return Ok(Box::new(OneDriveTransferWriter {
                    backend: self.clone(),
                    total_size: 0,
                    offset: 0,
                    buffer: Vec::new(),
                    upload_url: None,
                    upload_target: None,
                    empty_new: None,
                    empty_overwrite: Some(item),
                    committed: false,
                }));
            }
            let token = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Operation cancelled"),
                result = self.get_valid_token() => result?,
            };
            let target = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Operation cancelled"),
                result = self.resolve_upload_parent(&token, path) => result?,
            };
            return Ok(Box::new(OneDriveTransferWriter {
                backend: self.clone(),
                total_size: 0,
                offset: 0,
                buffer: Vec::new(),
                upload_url: None,
                upload_target: None,
                empty_new: Some((target.drive_id, target.parent_id, target.name)),
                empty_overwrite: None,
                committed: false,
            }));
        }
        let token = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Operation cancelled"),
            result = self.get_valid_token() => result?,
        };
        let (url, body, if_match, upload_target) = if let Some(item) = overwrite {
            let url = format!(
                "{}/drives/{}/items/{}/createUploadSession",
                self.base_url,
                Self::encode_component(&item.drive_id),
                Self::encode_component(&item.item_id)
            );
            let target = OneDriveUploadTarget {
                drive_type: item.drive_type.clone(),
                metadata_url: item.metadata_url.clone(),
                name: item.name.clone(),
                conflict_behavior: "replace",
                e_tag: item.e_tag.clone(),
            };
            (
                url,
                serde_json::json!({ "deferCommit": true }),
                item.e_tag,
                target,
            )
        } else {
            let target = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Operation cancelled"),
                result = self.resolve_upload_parent(&token, path) => result?,
            };
            let url = format!(
                "{}/drives/{}/items/{}:/{}:/createUploadSession",
                self.base_url,
                Self::encode_component(&target.drive_id),
                Self::encode_component(&target.parent_id),
                Self::encode_component(&target.name)
            );
            let upload_target = OneDriveUploadTarget {
                drive_type: target.drive_type.clone(),
                metadata_url: target.metadata_url.clone(),
                name: target.name.clone(),
                conflict_behavior: "fail",
                e_tag: None,
            };
            (
                url,
                serde_json::json!({
                    "item": { "@microsoft.graph.conflictBehavior": "fail" },
                    "deferCommit": true
                }),
                None,
                upload_target,
            )
        };
        let upload_url = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Operation cancelled"),
            result = self.create_upload_session(&token, &url, body, if_match.as_deref()) => result?,
        };
        if cancel.is_cancelled() {
            self.cancel_upload_session_url(&upload_url).await;
            bail!("Operation cancelled");
        }
        Ok(Box::new(OneDriveTransferWriter {
            backend: self.clone(),
            total_size: size,
            offset: 0,
            buffer: Vec::new(),
            upload_url: Some(upload_url),
            upload_target: Some(upload_target),
            empty_new: None,
            empty_overwrite: None,
            committed: false,
        }))
    }

    async fn get_valid_token(&self) -> Result<String> {
        self.token_store.get_valid_token().await
    }
}

#[async_trait]
impl StorageBackend for OneDriveBackend {
    fn storage_uri(&self, path: &Path) -> Result<String> {
        let mut uri = reqwest::Url::parse("od://placeholder/")?;
        uri.set_path(&format!(
            "/{}",
            path.to_string_lossy().trim_start_matches('/')
        ));
        Ok(format!("od://{}", uri.path().trim_start_matches('/')))
    }

    fn scope_id(&self) -> String {
        "od://".to_string()
    }

    fn scope_id_for_path(&self, path: &Path) -> String {
        let parts = Self::path_parts(path);
        match parts.first().map(String::as_str) {
            Some("onedrive") => "od://me".to_string(),
            Some("shared") => parts
                .get(1)
                .map(|slug| format!("od://shared/{}", slug))
                .unwrap_or_else(|| "od://shared".to_string()),
            Some("sites") => match (parts.get(1), parts.get(2)) {
                (Some(site), Some(library)) => format!("od://sites/{}/{}", site, library),
                (Some(site), None) => format!("od://sites/{}", site),
                _ => "od://sites".to_string(),
            },
            _ => "od://root".to_string(),
        }
    }

    fn preview_policy(&self) -> super::PreviewPolicy {
        super::PreviewPolicy::Remote
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let token = self.get_valid_token().await?;
        match self.resolve_path(&token, path).await? {
            ResolvedPath::Root => {
                let drive = self.fetch_me_drive(&token).await?;
                let drive_label = if drive
                    .drive_type
                    .as_deref()
                    .map(|kind| kind.eq_ignore_ascii_case("personal"))
                    .unwrap_or(false)
                {
                    "OneDrive"
                } else {
                    "OneDrive for Business"
                };
                let mut entries = vec![
                    FileMetadata {
                        path: PathBuf::from("/onedrive"),
                        display_name: Some(format!("onedrive[{}]", drive_label)),
                        size: 0,
                        is_dir: true,
                        is_symlink: false,
                        modified: None,
                        hash: None,
                    },
                    FileMetadata {
                        path: PathBuf::from("/shared"),
                        display_name: Some("shared[Shared with me]".to_string()),
                        size: 0,
                        is_dir: true,
                        is_symlink: false,
                        modified: None,
                        hash: None,
                    },
                ];
                match self.fetch_sites(&token).await {
                    Ok(sites) => {
                        entries.extend(sites.iter().map(Self::site_entry_metadata));
                    }
                    Err(error) if Self::is_permission_error(&error) => {
                        log::warn!(
                            "SharePoint site discovery skipped (permission missing or personal account): {:#}",
                            error
                        );
                    }
                    Err(error) => return Err(error),
                }
                Ok(entries)
            }
            ResolvedPath::SitesRoot => {
                let sites = self.fetch_sites(&token).await?;
                Ok(sites.iter().map(Self::site_entry_metadata).collect())
            }
            ResolvedPath::OneDrive { rel } => {
                self.list_drive_children(&token, &DriveRef::Me, &rel, path)
                    .await
            }
            ResolvedPath::SharedRoot => {
                let entries = self
                    .fetch_shared_entries(&token, None, Path::new("/shared"))
                    .await?;
                Ok(entries.iter().map(Self::metadata_from_shared).collect())
            }
            ResolvedPath::Shared { entry } => {
                if !entry.is_dir {
                    anyhow::bail!("Not a directory: {}", entry.path.display());
                }
                let parent_path = entry.path.clone();
                let entries = self
                    .fetch_shared_entries(&token, Some(&entry), &parent_path)
                    .await?;
                Ok(entries.iter().map(Self::metadata_from_shared).collect())
            }
            ResolvedPath::SiteRoot { site } => {
                let drives = self.fetch_site_drives(&token, &site.id).await?;
                Ok(drives
                    .iter()
                    .map(|drive| Self::site_drive_metadata(&site, drive))
                    .collect())
            }
            ResolvedPath::Drive { drive, rel, .. } => {
                self.list_drive_children(&token, &drive, &rel, path).await
            }
        }
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let token = self.get_valid_token().await?;
        match self.resolve_path(&token, path).await? {
            ResolvedPath::Root => Ok(FileMetadata {
                path: PathBuf::from("/"),
                display_name: Some("od://".to_string()),
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            }),
            ResolvedPath::SitesRoot => Ok(FileMetadata {
                path: PathBuf::from("/sites"),
                display_name: Some("sites".to_string()),
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            }),
            ResolvedPath::OneDrive { rel } => {
                if rel.as_os_str().is_empty() {
                    Ok(FileMetadata {
                        path: PathBuf::from("/onedrive"),
                        display_name: Some("onedrive[OneDrive]".to_string()),
                        size: 0,
                        is_dir: true,
                        is_symlink: false,
                        modified: None,
                        hash: None,
                    })
                } else {
                    self.get_drive_path_metadata(&token, &DriveRef::Me, &rel, path)
                        .await
                }
            }
            ResolvedPath::SharedRoot => Ok(FileMetadata {
                path: PathBuf::from("/shared"),
                display_name: Some("shared[Shared with me]".to_string()),
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            }),
            ResolvedPath::Shared { entry } => Ok(Self::metadata_from_shared(&entry)),
            ResolvedPath::SiteRoot { site } => Ok(FileMetadata {
                path: PathBuf::from(format!("/sites/{}", site.slug)),
                display_name: Some(format!("{}[{}]", site.slug, site.display_name)),
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: site.modified,
                hash: None,
            }),
            ResolvedPath::Drive { drive, rel, .. } => {
                if rel.as_os_str().is_empty() {
                    Ok(FileMetadata {
                        path: path.clone(),
                        display_name: None,
                        size: 0,
                        is_dir: true,
                        is_symlink: false,
                        modified: None,
                        hash: None,
                    })
                } else {
                    self.get_drive_path_metadata(&token, &drive, &rel, path)
                        .await
                }
            }
        }
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let meta = self.get_metadata(path).await?;
        meta.hash.context("OneDrive item has no hash")
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot read a directory");
                }
                self.drive_content_url(&drive, &rel)
            }
            ItemTarget::Shared { entry } => {
                if entry.is_dir {
                    anyhow::bail!("Cannot read a directory");
                }
                self.item_by_id_content_url(&entry.drive_id, &entry.item_id)
            }
        };
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let response = Self::ensure_success(response, "read file").await?;
        Ok(response.bytes().await?.to_vec())
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => self.drive_content_url(&drive, &rel),
            ItemTarget::Shared { entry } => {
                self.item_by_id_content_url(&entry.drive_id, &entry.item_id)
            }
        };
        let range_header = format!(
            "bytes={}-{}",
            offset,
            offset.saturating_add(length.saturating_sub(1))
        );
        let response = self
            .client
            .get(url)
            .header("Range", range_header)
            .bearer_auth(token)
            .send()
            .await?;
        let response = Self::ensure_success(response, "read file range").await?;
        bounded_range_response(response, offset, length).await
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot write to a directory");
                }
                self.drive_content_url(&drive, &rel)
            }
            ItemTarget::Shared { entry } => {
                if entry.is_dir {
                    anyhow::bail!("Cannot write to a directory");
                }
                self.item_by_id_content_url(&entry.drive_id, &entry.item_id)
            }
        };
        let response = self
            .client
            .put(url)
            .bearer_auth(token)
            .body(data.to_vec())
            .send()
            .await?;
        Self::ensure_success(response, "write file").await?;
        Ok(())
    }

    fn supports_transfer_write(&self) -> bool {
        true
    }

    async fn begin_transfer_write(&self, _path: &PathBuf) -> Result<Box<dyn TransferWriteSession>> {
        bail!("OneDrive transfer writes require a known file size")
    }

    async fn begin_transfer_write_sized(
        &self,
        path: &PathBuf,
        size: u64,
    ) -> Result<Box<dyn TransferWriteSession>> {
        self.begin_write_internal(path, size, None, &CancellationToken::new())
            .await
    }

    async fn prepare_transfer_overwrite(
        &self,
        path: &PathBuf,
    ) -> Result<Option<Box<dyn TransferOverwriteTarget>>> {
        let token = match self.get_valid_token().await {
            Ok(token) => token,
            Err(_) => return Ok(None),
        };
        let item = match self.resolve_existing_item_ref(&token, path).await {
            Ok(item) => item,
            Err(_) => return Ok(None),
        };
        if item.is_dir || item.e_tag.is_none() {
            return Ok(None);
        }
        Ok(Some(Box::new(OneDriveOverwriteTarget {
            backend: self.clone(),
            path: path.clone(),
            item,
        })))
    }

    fn begin_transfer_session(&self) -> Option<Box<dyn TransferSession>> {
        Some(Box::new(OneDriveTransferSession {
            backend: self.clone(),
        }))
    }

    async fn copy_to_local_file(
        &self,
        path: &PathBuf,
        dest: &std::path::Path,
        max_bytes: u64,
        cancel: &CancellationToken,
        progress: Option<super::ProgressCallback>,
    ) -> Result<u64> {
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot read a directory");
                }
                self.drive_content_url(&drive, &rel)
            }
            ItemTarget::Shared { entry } => {
                if entry.is_dir {
                    anyhow::bail!("Cannot read a directory");
                }
                self.item_by_id_content_url(&entry.drive_id, &entry.item_id)
            }
        };
        let response = self.client.get(url).bearer_auth(token).send().await?;
        let mut response = Self::ensure_success(response, "preview download").await?;
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dest)
            .await?;
        let mut total = 0u64;
        loop {
            let response_chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(anyhow::anyhow!("Operation cancelled")),
                result = response.chunk() => result,
            };
            let Some(chunk) = response_chunk.context("Failed to read OneDrive preview stream")?
            else {
                break;
            };
            let next = total.saturating_add(chunk.len() as u64);
            if max_bytes > 0 && next > max_bytes {
                anyhow::bail!("File exceeds external preview input limit");
            }
            file.write_all(&chunk).await?;
            total = next;
            if let Some(progress) = &progress {
                progress(total, 0, "Loading input".to_string());
            }
        }
        file.flush().await?;
        Ok(total)
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot delete the drive root");
                }
                self.drive_item_url(&drive, &rel)
            }
            ItemTarget::Shared { entry } => self.item_by_id_url(&entry.drive_id, &entry.item_id),
        };
        let response = self.client.delete(url).bearer_auth(token).send().await?;
        Self::ensure_success(response, "delete file").await?;
        Ok(())
    }

    fn kind(&self) -> BackendKind {
        BackendKind::OneDrive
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

    async fn create_dir(&self, path: &PathBuf, recursive: bool) -> Result<()> {
        self.create_dir_inner(path, recursive).await
    }

    async fn rename_entry(&self, from: &PathBuf, to: &PathBuf, overwrite: bool) -> Result<()> {
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
        self.copy_or_move(from, to, true, overwrite, &ctx).await
    }

    async fn delete_entry(
        &self,
        path: &PathBuf,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        if !recursive {
            if let Ok(meta) = self.get_metadata(path).await {
                if meta.is_dir {
                    anyhow::bail!(
                        "Directory delete requires recursive mode: {}",
                        path.display()
                    );
                }
            }
        }
        let token = self.get_valid_token().await?;
        let target = self.resolve_operation_target(&token, path).await?;
        let url = match target {
            ItemTarget::Drive { drive, rel } => {
                if rel.as_os_str().is_empty() {
                    anyhow::bail!("Cannot delete the drive root");
                }
                self.drive_item_url(&drive, &rel)
            }
            ItemTarget::Shared { entry } => self.item_by_id_url(&entry.drive_id, &entry.item_id),
        };
        let response = self.client.delete(url).bearer_auth(token).send().await?;
        Self::ensure_success(response, "delete item").await?;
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
        self.copy_or_move(src, dest, false, options.overwrite, ctx)
            .await
    }

    async fn move_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &MoveOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        self.copy_or_move(src, dest, true, options.overwrite, ctx)
            .await
    }

    async fn set_mode(
        &self,
        _path: &PathBuf,
        _mode: u32,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chmod is not supported by OneDrive")
    }

    async fn set_owner(
        &self,
        _path: &PathBuf,
        _owner: Option<&str>,
        _group: Option<&str>,
        _recursive: bool,
        _ctx: &OperationContext,
    ) -> Result<()> {
        anyhow::bail!("chown is not supported by OneDrive")
    }
}

#[derive(Deserialize)]
struct GraphListResponse<T> {
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink", default)]
    next_link: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    folder: Option<serde_json::Value>,
    #[serde(default)]
    file: Option<GraphFile>,
    #[serde(rename = "lastModifiedDateTime", default)]
    last_modified_date_time: Option<DateTime<Utc>>,
    #[serde(rename = "eTag", default)]
    e_tag: Option<String>,
    #[serde(rename = "remoteItem", default)]
    remote_item: Option<GraphRemoteItem>,
    #[serde(rename = "parentReference", default)]
    parent_reference: Option<GraphItemReference>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphRemoteItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    folder: Option<serde_json::Value>,
    #[serde(default)]
    file: Option<GraphFile>,
    #[serde(rename = "parentReference", default)]
    parent_reference: Option<GraphItemReference>,
    #[serde(rename = "lastModifiedDateTime", default)]
    last_modified_date_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphItemReference {
    #[serde(rename = "driveId", default)]
    drive_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphDrive {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(rename = "driveType", default)]
    drive_type: Option<String>,
    #[serde(rename = "webUrl", default)]
    web_url: Option<String>,
    #[serde(rename = "lastModifiedDateTime", default)]
    last_modified_date_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphSite {
    #[serde(default)]
    id: String,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "webUrl", default)]
    web_url: Option<String>,
    #[serde(rename = "isPersonalSite", default)]
    is_personal_site: Option<bool>,
    #[serde(rename = "lastModifiedDateTime", default)]
    last_modified_date_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphFile {
    #[serde(default)]
    hashes: GraphHashes,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GraphHashes {
    #[serde(rename = "sha1Hash", default)]
    sha1_hash: Option<String>,
}

pub mod auth {
    use super::*;
    use oauth2::TokenResponse;

    pub fn oauth_http_client() -> Result<reqwest::Client> {
        reqwest::ClientBuilder::new()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Failed to build OAuth HTTP client")
    }

    pub fn create_client(
        client_id: &str,
        tenant_id: &str,
        redirect_uri: Option<&str>,
    ) -> Result<OneDriveAuthClient> {
        let tenant_id = tenant_id.trim();
        if tenant_id.is_empty() {
            anyhow::bail!("OneDrive tenant_id is not configured");
        }
        let auth_url = AuthUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/authorize",
            tenant_id
        ))
        .map_err(|error| {
            anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error)
        })?;
        let token_url = TokenUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
            tenant_id
        ))
        .map_err(|error| {
            anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error)
        })?;
        let device_auth_url = DeviceAuthorizationUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/devicecode",
            tenant_id
        ))
        .map_err(|error| {
            anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error)
        })?;

        let mut client = BasicClient::new(ClientId::new(client_id.to_string()))
            .set_auth_uri(auth_url)
            .set_token_uri(token_url)
            .set_device_authorization_url(device_auth_url);

        if let Some(uri) = redirect_uri
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let redirect = RedirectUrl::new(uri.to_string()).map_err(|error| {
                anyhow::anyhow!(
                    "Invalid [storage.onedrive] redirect_uri '{}': {}",
                    uri,
                    error
                )
            })?;
            client = client.set_redirect_uri(redirect);
        }
        Ok(client)
    }

    pub async fn authenticate_device_flow(client: &OneDriveAuthClient) -> Result<TokenData> {
        let http_client = oauth_http_client()?;
        let device_auth_res: oauth2::StandardDeviceAuthorizationResponse = client
            .exchange_device_code()
            .add_scope(oauth2::Scope::new("files.readwrite.all".to_string()))
            .add_scope(oauth2::Scope::new("sites.readwrite.all".to_string()))
            .add_scope(oauth2::Scope::new("offline_access".to_string()))
            .request_async(&http_client)
            .await
            .map_err(|error| match error {
                oauth2::RequestTokenError::ServerResponse(response) => {
                    anyhow::anyhow!("OneDrive device-code request failed: {}", response)
                }
                other => anyhow::anyhow!(
                    "OneDrive device-code request failed: {:#}",
                    anyhow::Error::new(other)
                ),
            })?;

        log::debug!(
            "OneDrive device flow started: verification_uri={:?}, expires_in={}s, interval={}s",
            device_auth_res.verification_uri(),
            device_auth_res.expires_in().as_secs(),
            device_auth_res.interval().as_secs()
        );
        let expires_minutes = device_auth_res.expires_in().as_secs().div_ceil(60);
        eprintln!(
            "Open this URL in a browser on your local machine:\n  {}\n\nEnter this code (valid for about {} minutes):\n  {}\n\nWaiting for authorization...",
            device_auth_res.verification_uri(),
            expires_minutes,
            device_auth_res.user_code().secret()
        );

        let token_res = client
            .exchange_device_access_token(&device_auth_res)
            .request_async(&http_client, tokio::time::sleep, None)
            .await
            .map_err(|error| match error {
                oauth2::RequestTokenError::ServerResponse(response) => {
                    anyhow::anyhow!("OneDrive token request failed: {}", response)
                }
                other => anyhow::anyhow!(
                    "OneDrive token request failed: {:#}",
                    anyhow::Error::new(other)
                ),
            })?;

        Ok(TokenData {
            access_token: token_res.access_token().secret().to_string(),
            refresh_token: token_res.refresh_token().map(|r| r.secret().to_string()),
            expiry: token_res
                .expires_in()
                .and_then(|d| chrono::Duration::from_std(d).ok())
                .map(|d| Utc::now() + d),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_backend(server_uri: &str) -> OneDriveBackend {
        let token_data = TokenData {
            access_token: "test_access".to_string(),
            refresh_token: Some("test_refresh".to_string()),
            expiry: Some(Utc::now() + chrono::Duration::hours(1)),
        };
        let auth_client = auth::create_client("id", "common", None).unwrap();
        OneDriveBackend::new(token_data, auth_client, None).with_base_url(server_uri.to_string())
    }

    #[tokio::test]
    async fn range_response_is_bounded_and_checks_offsets() -> Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/partial"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 2-4/10")
                    .set_body_bytes(b"cde"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/ignored"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abcdefghij"))
            .mount(&server)
            .await;
        let client = Client::new();
        let partial = format!("{}/partial", server.uri());
        let ignored = format!("{}/ignored", server.uri());
        assert_eq!(
            bounded_range_response(client.get(&partial).send().await?, 2, 3).await?,
            b"cde"
        );
        assert!(
            bounded_range_response(client.get(&partial).send().await?, 0, 3)
                .await
                .is_err()
        );
        assert!(
            bounded_range_response(client.get(&ignored).send().await?, 0, 3)
                .await
                .is_err()
        );
        assert!(
            bounded_range_response(client.get(&ignored).send().await?, 2, 20)
                .await
                .is_err()
        );
        assert_eq!(
            bounded_range_response(client.get(&ignored).send().await?, 0, 10).await?,
            b"abcdefghij"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_root_lists_onedrive_and_sites_with_slugs() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "drive-me",
                "driveType": "business",
                "name": "Documents"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"site-a","displayName":"Marketing Team","webUrl":"https://contoso.sharepoint.com/sites/marketing","isPersonalSite":false},
                    {"id":"site-b","displayName":"Marketing Team","webUrl":"https://contoso.sharepoint.com/sites/marketing2","isPersonalSite":false},
                    {"id":"site-p","displayName":"Personal","webUrl":"https://contoso-my.sharepoint.com/personal/user","isPersonalSite":true}
                ]
            })))
            .mount(&server)
            .await;

        let entries = backend.list_directory(&PathBuf::from("/")).await?;
        let names: Vec<String> = entries
            .iter()
            .map(|entry| {
                entry
                    .display_name
                    .clone()
                    .unwrap_or_else(|| entry.path.display().to_string())
            })
            .collect();
        assert!(names.contains(&"onedrive[OneDrive for Business]".to_string()));
        assert!(names.contains(&"shared[Shared with me]".to_string()));
        assert!(names.contains(&"marketing-team[Marketing Team]".to_string()));
        assert!(names.contains(&"marketing-team-2[Marketing Team]".to_string()));
        assert!(!names.iter().any(|name| name.contains("Personal")));
        let site_entry = entries
            .iter()
            .find(|entry| entry.path.as_path() == Path::new("/sites/marketing-team"))
            .unwrap();
        assert_eq!(
            site_entry.display_name.as_deref(),
            Some("marketing-team[Marketing Team]")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_site_library_listing_and_drive_children() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/sites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"site-a","displayName":"Marketing","webUrl":"https://contoso.sharepoint.com/sites/marketing"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sites/site-a/drives"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"drive-docs","name":"Documents","driveType":"documentLibrary"},
                    {"id":"drive-cache","name":"Cache","driveType":"system"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/drive-docs/root:/folder:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {
                        "id":"item-1",
                        "name":"report.docx",
                        "size": 42,
                        "file": {"hashes":{"sha1Hash":"abc"}},
                        "lastModifiedDateTime":"2024-01-01T00:00:00Z"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let libs = backend
            .list_directory(&PathBuf::from("/sites/marketing"))
            .await?;
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].path, PathBuf::from("/sites/marketing/documents"));
        assert_eq!(
            libs[0].display_name.as_deref(),
            Some("documents[Documents]")
        );

        let entries = backend
            .list_directory(&PathBuf::from("/sites/marketing/documents/folder"))
            .await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].path,
            PathBuf::from("/sites/marketing/documents/folder/report.docx")
        );
        assert_eq!(entries[0].hash.as_deref(), Some("abc"));
        Ok(())
    }

    #[tokio::test]
    async fn test_root_falls_back_when_sites_are_forbidden() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"personal","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sites"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {"code":"accessDenied","message":"Access denied"}
            })))
            .mount(&server)
            .await;

        let entries = backend.list_directory(&PathBuf::from("/")).await?;
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .any(|entry| entry.path.as_path() == Path::new("/onedrive")));
        assert!(entries
            .iter()
            .any(|entry| entry.path.as_path() == Path::new("/shared")));
        Ok(())
    }

    #[tokio::test]
    async fn test_list_directory_paginates_and_encodes_paths() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/a%20b:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"1","name":"first.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"}
                ],
                "@odata.nextLink": format!("{}/page2", server.uri())
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"2","name":"second.txt","size":2,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"}
                ]
            })))
            .mount(&server)
            .await;

        let entries = backend
            .list_directory(&PathBuf::from("/onedrive/a b"))
            .await?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, PathBuf::from("/onedrive/a b/first.txt"));
        assert_eq!(entries[1].path, PathBuf::from("/onedrive/a b/second.txt"));
        Ok(())
    }

    #[test]
    fn test_next_link_validation() {
        let base = "https://graph.microsoft.com/v1.0";
        assert_eq!(
            OneDriveBackend::resolve_next_link(
                base,
                "https://graph.microsoft.com/v1.0/me/drive/root/children?$skiptoken=a"
            )
            .unwrap(),
            "https://graph.microsoft.com/v1.0/me/drive/root/children?$skiptoken=a"
        );
        assert_eq!(
            OneDriveBackend::resolve_next_link(base, "/v1.0/me/drive?$skiptoken=b").unwrap(),
            "https://graph.microsoft.com/v1.0/me/drive?$skiptoken=b"
        );
        for invalid in [
            "https://attacker.example/v1.0/me/drive",
            "http://graph.microsoft.com/v1.0/me/drive",
            "https://user@graph.microsoft.com/v1.0/me/drive",
            "https://user:pass@graph.microsoft.com/v1.0/me/drive",
            "//attacker.example/v1.0/me/drive",
        ] {
            assert!(
                OneDriveBackend::resolve_next_link(base, invalid).is_err(),
                "nextLink should be rejected: {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn test_list_directory_rejects_untrusted_next_link() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/folder:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [],
                "@odata.nextLink": "https://attacker.example/steal"
            })))
            .mount(&server)
            .await;
        let error = backend
            .list_directory(&PathBuf::from("/onedrive/folder"))
            .await
            .expect_err("untrusted nextLink must fail");
        assert!(
            format!("{:#}", error).contains("Rejected @odata.nextLink"),
            "unexpected error: {:#}",
            error
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_shared_with_me_listing_and_navigation() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/sharedWithMe"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{
                    "id": "shared-1",
                    "name": "Shared Folder",
                    "size": 0,
                    "folder": {},
                    "lastModifiedDateTime": "2024-01-01T00:00:00Z",
                    "remoteItem": {
                        "id": "remote-folder",
                        "name": "Shared Folder",
                        "folder": {},
                        "size": 0,
                        "parentReference": {"driveId": "remote-drive"},
                        "lastModifiedDateTime": "2024-01-01T00:00:00Z"
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/remote-drive/items/remote-folder/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{
                    "id": "remote-file",
                    "name": "shared file.txt",
                    "size": 5,
                    "file": {"hashes":{"sha1Hash":"s1"}},
                    "lastModifiedDateTime": "2024-01-01T00:00:00Z"
                }]
            })))
            .mount(&server)
            .await;

        let shared = backend.list_directory(&PathBuf::from("/shared")).await?;
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].path, PathBuf::from("/shared/shared-folder"));
        assert_eq!(
            shared[0].display_name.as_deref(),
            Some("shared-folder[Shared Folder]")
        );
        assert!(shared[0].is_dir);

        let children = backend
            .list_directory(&PathBuf::from("/shared/shared-folder"))
            .await?;
        assert_eq!(children.len(), 1);
        assert_eq!(
            children[0].path,
            PathBuf::from("/shared/shared-folder/shared-file.txt")
        );
        assert_eq!(children[0].hash.as_deref(), Some("s1"));
        Ok(())
    }

    #[tokio::test]
    async fn test_legacy_onedrive_path_is_rejected() -> Result<()> {
        let backend = test_backend("http://127.0.0.1:1");
        let error = backend
            .get_metadata(&PathBuf::from("/old/path.txt"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Invalid OneDrive path"));
        Ok(())
    }

    #[test]
    fn test_scope_ids_are_drive_specific() {
        let backend = test_backend("http://127.0.0.1:1");
        assert_eq!(
            backend.scope_id_for_path(Path::new("/onedrive/a")),
            "od://me"
        );
        assert_eq!(
            backend.scope_id_for_path(Path::new("/sites/marketing/documents/a")),
            "od://sites/marketing/documents"
        );
        assert_eq!(
            backend.scope_id_for_path(Path::new("/shared/foo/a")),
            "od://shared/foo"
        );
        assert_eq!(backend.scope_id_for_path(Path::new("/")), "od://root");
    }

    #[tokio::test]
    async fn test_get_metadata_write_and_delete_on_onedrive() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let item = serde_json::json!({
            "id": "file-id",
            "name": "file.txt",
            "size": 4,
            "file": {"hashes":{"sha1Hash":"abc"}},
            "lastModifiedDateTime":"2024-01-01T00:00:00Z"
        });
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(item))
            .mount(&server)
            .await;
        let meta = backend
            .get_metadata(&PathBuf::from("/onedrive/dir/file.txt"))
            .await?;
        assert_eq!(meta.path, PathBuf::from("/onedrive/dir/file.txt"));
        assert_eq!(meta.size, 4);
        assert_eq!(meta.hash.as_deref(), Some("abc"));

        Mock::given(method("PUT"))
            .and(path("/me/drive/root:/dir/file.txt:/content"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        backend
            .write_file(&PathBuf::from("/onedrive/dir/file.txt"), b"data")
            .await?;

        Mock::given(method("DELETE"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        backend
            .delete_file(&PathBuf::from("/onedrive/dir/file.txt"))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_cross_drive_copy_and_move_use_drive_ids() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());

        // Destination existence check for /sites/marketing/documents/dest.txt (404),
        // parent drive lookup, destination folder (root) id, source item id,
        // copy request, and monitor polling.
        Mock::given(method("GET"))
            .and(path("/sites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value":[{"id":"site-a","displayName":"Marketing"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sites/site-a/drives"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value":[{"id":"drive-docs","name":"Documents","driveType":"documentLibrary"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/src.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"src-id","name":"src.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/drive-docs/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"site-root","name":"root","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/drive-docs/root:/dest.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/src-id/copy"))
            .and(body_string_contains("drive-docs"))
            .and(body_string_contains("site-root"))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("Location", format!("{}/monitor-copy", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/monitor-copy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status":"completed"
            })))
            .mount(&server)
            .await;
        backend
            .copy_entry(
                &PathBuf::from("/onedrive/src.txt"),
                &PathBuf::from("/sites/marketing/documents/dest.txt"),
                &CopyOptions {
                    overwrite: false,
                    recursive: true,
                },
                &ctx,
            )
            .await?;

        // Cross-drive move: copy succeeds then source is deleted.
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/move.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"move-id","name":"move.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/drive-docs/root:/moved.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/move-id/copy"))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("Location", format!("{}/monitor-move", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/monitor-move"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"status":"completed"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drives/drive-me/items/move-id"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .move_entry(
                &PathBuf::from("/onedrive/move.txt"),
                &PathBuf::from("/sites/marketing/documents/moved.txt"),
                &MoveOptions { overwrite: false },
                &ctx,
            )
            .await?;
        Ok(())
    }

    async fn mount_onedrive_overwrite_base(
        server: &MockServer,
        source_path: &str,
        destination_path: &str,
    ) {
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"root-id","name":"root","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(source_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"src-id","name":"src.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(destination_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"dest-id","name":"dest.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn test_onedrive_overwrite_failure_restores_destination() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_onedrive_overwrite_base(
            &server,
            "/me/drive/root:/src.txt",
            "/me/drive/root:/dest.txt",
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path("/drives/drive-me/items/dest-id"))
            .and(body_string_contains(".tmado-backup-"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"dest-id"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drives/drive-me/items/src-id"))
            .respond_with(ResponseTemplate::new(500).set_body_string("move failed"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drives/drive-me/items/dest-id"))
            .and(body_string_contains("\"name\":\"dest.txt\""))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"dest-id"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        assert!(backend
            .rename_entry(
                &PathBuf::from("/onedrive/src.txt"),
                &PathBuf::from("/onedrive/dest.txt"),
                true,
            )
            .await
            .is_err());
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_onedrive_overwrite_success_removes_backup() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
        mount_onedrive_overwrite_base(
            &server,
            "/me/drive/root:/src.txt",
            "/me/drive/root:/dest.txt",
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path("/drives/drive-me/items/dest-id"))
            .and(body_string_contains(".tmado-backup-"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"dest-id"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/src-id/copy"))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("Location", format!("{}/monitor-overwrite", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/monitor-overwrite"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"status":"completed"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drives/drive-me/items/dest-id"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        backend
            .copy_entry(
                &PathBuf::from("/onedrive/src.txt"),
                &PathBuf::from("/onedrive/dest.txt"),
                &CopyOptions {
                    overwrite: true,
                    recursive: false,
                },
                &ctx,
            )
            .await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_list_directory_propagates_http_error() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/root/children"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&server)
            .await;
        let result = backend.list_directory(&PathBuf::from("/onedrive")).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("500"));
        Ok(())
    }

    #[tokio::test]
    async fn test_expired_token_without_refresh_is_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let token = TokenData {
            access_token: "expired".to_string(),
            refresh_token: None,
            expiry: Some(Utc::now() - chrono::Duration::hours(1)),
        };
        save_token(&token_path, &token)?;
        let auth_client = auth::create_client("id", "common", None)?;
        let backend = OneDriveBackend::new(token, auth_client, Some(token_path));
        let result = backend.list_directory(&PathBuf::from("/onedrive")).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no refresh token"));
        Ok(())
    }

    #[test]
    fn test_create_client_optional_redirect_uri() -> Result<()> {
        assert!(auth::create_client("id", "common", None).is_ok());
        assert!(auth::create_client("id", "common", Some("")).is_ok());
        assert!(auth::create_client("id", "common", Some("   ")).is_ok());
        assert!(auth::create_client("id", "common", Some("http://localhost:8080")).is_ok());
        assert!(auth::create_client("id", "common", Some("not a url")).is_err());
        assert!(auth::create_client("id", "", None).is_err());
        Ok(())
    }

    #[test]
    fn test_save_and_load_token_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested").join("token.json");
        let token = TokenData {
            access_token: "access".to_string(),
            refresh_token: Some("refresh".to_string()),
            expiry: Some(Utc::now()),
        };
        save_token(&path, &token)?;
        let loaded = load_token(&path)?;
        assert_eq!(loaded.access_token, "access");
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh"));
        assert!(loaded.expiry.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_save_token_sets_owner_only_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state").join("token.json");
        let token = TokenData {
            access_token: "access".to_string(),
            refresh_token: None,
            expiry: None,
        };
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, b"{}")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        save_token(&path, &token)?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load_token(&path)?.access_token, "access");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_save_token_overwrites_read_only_existing_token() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state").join("token.json");
        let token = TokenData {
            access_token: "renewed".to_string(),
            refresh_token: Some("refresh".to_string()),
            expiry: None,
        };
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, b"old")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))?;
        save_token(&path, &token)?;
        assert_eq!(load_token(&path)?.access_token, "renewed");
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[test]
    fn test_save_token_error_includes_failed_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, b"not a directory")?;
        let path = blocker.join("token.json");
        let token = TokenData {
            access_token: "access".to_string(),
            refresh_token: None,
            expiry: None,
        };
        let error = save_token(&path, &token).unwrap_err();
        let message = format!("{:#}", error);
        assert!(message.contains("Failed to create OneDrive token directory"));
        assert!(message.contains("blocked"));
        Ok(())
    }

    #[tokio::test]
    async fn copy_move_cancellation_interrupts_monitor_polling() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"personal","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"root-id","name":"root","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/src.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"src-id","name":"src.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dest.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/src-id/copy"))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("Location", format!("{}/slow-monitor", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/slow-monitor"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(2))
                    .set_body_json(serde_json::json!({"status":"completed"})),
            )
            .mount(&server)
            .await;
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
        let cancel = ctx.cancel.clone();
        let task = tokio::spawn(async move {
            backend
                .copy_entry(
                    &PathBuf::from("/onedrive/src.txt"),
                    &PathBuf::from("/onedrive/dest.txt"),
                    &CopyOptions {
                        overwrite: false,
                        recursive: true,
                    },
                    &ctx,
                )
                .await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let requests = server.received_requests().await.unwrap_or_default();
            if requests
                .iter()
                .any(|request| request.url.path() == "/slow-monitor")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "copy monitor polling did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("copy cancellation did not stop monitor polling")
            .expect("copy task panicked");
        let error = result.expect_err("slow monitor should have been cancelled");
        assert!(
            format!("{:#}", error).contains("Operation cancelled"),
            "unexpected error: {:#}",
            error
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_onedrive_backend_operations() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let caps = backend.capabilities();
        assert!(!caps.shell && !caps.elevation && !caps.chmod && !caps.chown);
        assert!(
            caps.create_dir && caps.copy && caps.move_items && caps.rename && caps.recursive_delete
        );
        assert_eq!(backend.kind(), BackendKind::OneDrive);
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());

        // mkdir (non-recursive).
        Mock::given(method("POST"))
            .and(path("/me/drive/root/children"))
            .and(body_string_contains("newdir"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id":"1"})))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .create_dir(&PathBuf::from("/onedrive/newdir"), false)
            .await?;
        server.verify().await;

        // rename/move via PATCH using item ids.
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/a.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"a-id","name":"a.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"root-id","name":"root","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/b.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"Documents"
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drives/drive-me/items/a-id"))
            .and(body_string_contains("b.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"2"})))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .rename_entry(
                &PathBuf::from("/onedrive/a.txt"),
                &PathBuf::from("/onedrive/b.txt"),
                false,
            )
            .await?;
        server.verify().await;

        // copy with async monitor polling via item-id endpoint.
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/src.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"src-id","name":"src.txt","size":1,"file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dest.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/src-id/copy"))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("Location", format!("{}/monitor", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/monitor"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"status":"completed"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        backend
            .copy_entry(
                &PathBuf::from("/onedrive/src.txt"),
                &PathBuf::from("/onedrive/dest.txt"),
                &CopyOptions {
                    overwrite: false,
                    recursive: true,
                },
                &ctx,
            )
            .await?;
        server.verify().await;

        // recursive delete.
        Mock::given(method("DELETE"))
            .and(path("/me/drive/root:/dir"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .delete_entry(&PathBuf::from("/onedrive/dir"), true, &ctx)
            .await?;
        server.verify().await;

        assert!(backend
            .set_mode(&PathBuf::from("/onedrive/a.txt"), 0o600, false, &ctx)
            .await
            .is_err());
        assert!(backend
            .set_owner(
                &PathBuf::from("/onedrive/a.txt"),
                Some("1000"),
                None,
                false,
                &ctx
            )
            .await
            .is_err());
        Ok(())
    }

    async fn mount_new_file_parent(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"parent-id","name":"dir","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn upload_session_streams_chunks_and_commits() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        let upload_url = format!("{}/upload-file", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/file.bin:/createUploadSession",
            ))
            .and(body_string_contains("conflictBehavior"))
            .and(body_string_contains("\"deferCommit\":true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-file"))
            .respond_with(ResponseTemplate::new(202))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-file"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id":"uploaded","name":"file.bin","size":1400000
            })))
            .expect(1)
            .mount(&server)
            .await;
        let size = 1_400_000usize;
        let data = vec![7u8; size];
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/file.bin");
        let mut writer = session.begin_write(&path, size as u64, &cancel).await?;
        writer.write_chunk(&data[..700_000]).await?;
        writer.write_chunk(&data[700_000..]).await?;
        writer.finish().await?;
        server.verify().await;
        let requests = server.received_requests().await.unwrap_or_default();
        let ranges: Vec<String> = requests
            .iter()
            .filter(|request| request.url.path() == "/upload-file")
            .filter_map(|request| request.headers.get("content-range"))
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            ranges,
            vec![
                format!("bytes 0-{}/{}", ONEDRIVE_UPLOAD_CHUNK_SIZE - 1, size),
                format!("bytes {}-{}/{}", ONEDRIVE_UPLOAD_CHUNK_SIZE, size - 1, size),
            ]
        );
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn upload_session_abort_deletes_upload_url() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        let upload_url = format!("{}/upload-abort", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/file.bin:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload-abort"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/file.bin");
        let mut writer = session.begin_write(&path, 3, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        writer.abort().await;
        server.verify().await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn overwrite_upload_session_uses_etag() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":3,"eTag":"\"etag-1\"","file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let upload_url = format!("{}/upload-overwrite", server.uri());
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/item-1/createUploadSession"))
            .and(header("if-match", "\"etag-1\""))
            .and(body_string_contains("deferCommit"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-overwrite"))
            .and(header("content-range", "bytes 0-3/4"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-overwrite"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let path = PathBuf::from("/onedrive/dir/file.txt");
        let target = backend
            .prepare_transfer_overwrite(&path)
            .await?
            .expect("overwrite target");
        let mut writer = target.begin_sized(4).await?;
        writer.write_chunk(b"new!").await?;
        writer.finish().await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn zero_byte_upload_creates_empty_file_only_on_finish() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/parent-id/children"))
            .and(body_string_contains("empty.txt"))
            .and(body_string_contains("conflictBehavior"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id":"empty-id","name":"empty.txt","size":0
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/empty.txt");
        let mut writer = session.begin_write(&path, 0, &cancel).await?;
        writer.write_chunk(b"").await?;
        let requests_before = server.received_requests().await.unwrap_or_default();
        assert!(!requests_before
            .iter()
            .any(|request| request.url.path() == "/drives/drive-me/items/parent-id/children"));
        writer.finish().await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn upload_session_conflict_is_reported() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/taken.txt:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "error":{"code":"nameAlreadyExists","message":"Another file exists"}
            })))
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let error = session
            .begin_write(&PathBuf::from("/onedrive/dir/taken.txt"), 4, &cancel)
            .await
            .err()
            .expect("conflict error");
        let text = format!("{:#}", error);
        assert!(
            text.contains("409") || text.contains("nameAlreadyExists"),
            "unexpected error: {text}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_session_final_conflict_reports_and_abort_deletes_session() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        let upload_url = format!("{}/upload-final-conflict", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/taken.txt:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-final-conflict"))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "error":{"code":"nameAlreadyExists","message":"Another file exists"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload-final-conflict"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/taken.txt");
        let mut writer = session.begin_write(&path, 3, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        let error = writer.finish().await.expect_err("final conflict");
        let text = format!("{:#}", error);
        assert!(
            text.contains("409") || text.contains("nameAlreadyExists"),
            "unexpected error: {text}"
        );
        writer.abort().await;
        server.verify().await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn personal_deferred_upload_commits_with_metadata_put() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"personal","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"parent-id","name":"dir","folder":{},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let upload_url = format!("{}/upload-personal", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/file.txt:/createUploadSession",
            ))
            .and(body_string_contains("\"deferCommit\":true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-personal"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .and(body_string_contains("@microsoft.graph.sourceUrl"))
            .and(body_string_contains(
                "\"@microsoft.graph.conflictBehavior\":\"fail\"",
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id":"uploaded","name":"file.txt","size":3
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/file.txt");
        let mut writer = session.begin_write(&path, 3, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        writer.finish().await?;
        server.verify().await;
        session.close().await;
        Ok(())
    }

    fn test_auth_client_with_token_url(token_url: String) -> OneDriveAuthClient {
        BasicClient::new(ClientId::new("test-client".to_string()))
            .set_auth_uri(AuthUrl::new("https://example.invalid/authorize".to_string()).unwrap())
            .set_token_uri(TokenUrl::new(token_url).unwrap())
            .set_device_authorization_url(
                DeviceAuthorizationUrl::new("https://example.invalid/device".to_string()).unwrap(),
            )
    }

    fn expired_token(refresh_token: Option<&str>) -> TokenData {
        TokenData {
            access_token: "old-access".to_string(),
            refresh_token: refresh_token.map(str::to_string),
            expiry: Some(Utc::now() - chrono::Duration::hours(1)),
        }
    }

    #[tokio::test]
    async fn expired_token_refreshes_once_and_shared_instances_use_new_token() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=refresh-1"))
            .and(body_string_contains("client_id=test-client"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token":"new-access",
                "refresh_token":"refresh-2",
                "expires_in":3600,
                "token_type":"Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old.clone(), auth.clone(), Some(token_path.clone()));
        assert_eq!(backend.get_valid_token().await?, "new-access");

        let second = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        assert_eq!(second.get_valid_token().await?, "new-access");
        server.verify().await;
        let saved = load_token(&token_path)?;
        assert_eq!(saved.access_token, "new-access");
        assert_eq!(saved.refresh_token.as_deref(), Some("refresh-2"));
        Ok(())
    }

    #[tokio::test]
    async fn transient_refresh_failure_honors_retry_after_and_external_token_update() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "120")
                    .set_body_json(serde_json::json!({
                        "error":"temporarily_unavailable",
                        "error_description":"try later"
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old.clone(), auth.clone(), Some(token_path.clone()))
            .with_refresh_backoff_secs(1);
        let first = backend
            .get_valid_token()
            .await
            .expect_err("transient failure");
        assert!(first.to_string().contains("429"));
        assert!(is_suppressed_token_error(&first));
        drop(backend);
        // A new backend instance (as created by completion/navigation) must
        // share the same suppression state.
        let backend = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        let second = backend
            .get_valid_token()
            .await
            .expect_err("suppressed failure");
        assert!(second.to_string().contains("429"));

        let updated = TokenData {
            access_token: "reauthed-access".to_string(),
            refresh_token: Some("reauthed-refresh".to_string()),
            expiry: Some(Utc::now() + chrono::Duration::hours(1)),
        };
        save_token(&token_path, &updated)?;
        assert_eq!(backend.get_valid_token().await?, "reauthed-access");
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn auth_refresh_failure_keeps_valid_access_token_and_suppresses_until_file_update(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = TokenData {
            access_token: "still-valid".to_string(),
            refresh_token: Some("revoked-refresh".to_string()),
            expiry: Some(Utc::now() + chrono::Duration::minutes(3)),
        };
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error":"invalid_grant",
                "error_description":"refresh token revoked"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        assert_eq!(backend.get_valid_token().await?, "still-valid");
        assert_eq!(backend.get_valid_token().await?, "still-valid");

        let updated = TokenData {
            access_token: "new-access".to_string(),
            refresh_token: Some("new-refresh".to_string()),
            expiry: Some(Utc::now() + chrono::Duration::hours(1)),
        };
        save_token(&token_path, &updated)?;
        assert_eq!(backend.get_valid_token().await?, "new-access");
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn expired_auth_refresh_failure_returns_error_without_retries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("revoked-refresh"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error":"invalid_grant",
                "error_description":"refresh token revoked"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path));
        let first = backend.get_valid_token().await.expect_err("auth failure");
        assert!(first.to_string().contains("invalid_grant"));
        let second = backend
            .get_valid_token()
            .await
            .expect_err("suppressed auth failure");
        assert!(second.to_string().contains("invalid_grant"));
        server.verify().await;
        Ok(())
    }

    #[test]
    fn retry_after_header_parses_seconds_and_http_date() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "15".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(15)));
        let future = Utc::now() + chrono::Duration::seconds(60);
        let formatted = future.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        headers.insert(reqwest::header::RETRY_AFTER, formatted.parse().unwrap());
        let parsed = parse_retry_after(&headers).expect("http date");
        assert!(parsed <= Duration::from_secs(60));
        assert!(parsed >= Duration::from_secs(55));
        headers.insert(reqwest::header::RETRY_AFTER, "not-a-date".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_failure_keeps_new_token_in_memory_and_disk_remains_old() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let token_dir = dir.path().join("state");
        std::fs::create_dir_all(&token_dir)?;
        let token_path = token_dir.join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token":"memory-access",
                "refresh_token":"refresh-2",
                "expires_in":3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        std::fs::set_permissions(&token_dir, std::fs::Permissions::from_mode(0o500))?;
        let result = backend.get_valid_token().await;
        let second = backend.get_valid_token().await;
        std::fs::set_permissions(&token_dir, std::fs::Permissions::from_mode(0o700))?;
        assert_eq!(result?, "memory-access");
        assert_eq!(second?, "memory-access");
        let saved = load_token(&token_path)?;
        assert_eq!(saved.access_token, "old-access");
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn dropped_completion_waiter_does_not_cancel_refresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(100))
                    .set_body_json(serde_json::json!({
                        "access_token":"background-access",
                        "refresh_token":"refresh-2",
                        "expires_in":3600
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        let timed_out =
            tokio::time::timeout(Duration::from_millis(10), backend.get_valid_token()).await;
        assert!(timed_out.is_err());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if load_token(&token_path)?.access_token == "background-access" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background refresh expired"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(backend.get_valid_token().await?, "background-access");
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn deferred_commit_failure_deletes_upload_session() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        mount_new_file_parent(&server).await;
        let upload_url = format!("{}/upload-commit-fail", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/parent-id:/file.bin:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-commit-fail"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-commit-fail"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "error":{"code":"nameAlreadyExists","message":"Another file exists"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/upload-commit-fail"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/onedrive/dir/file.bin");
        let mut writer = session.begin_write(&path, 3, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        let error = writer.finish().await.expect_err("commit conflict");
        assert!(format!("{:#}", error).contains("409"));
        writer.abort().await;
        server.verify().await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn overwrite_is_disabled_without_etag() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":3,"file":{"hashes":{}},
                "lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let path = PathBuf::from("/onedrive/dir/file.txt");
        assert!(backend.prepare_transfer_overwrite(&path).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn zero_byte_overwrite_uses_if_match() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir/empty.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-empty","name":"empty.txt","size":3,"eTag":"\"etag-empty\"",
                "file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/drives/drive-me/items/item-empty/content"))
            .and(header("if-match", "\"etag-empty\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-empty","name":"empty.txt","size":0
            })))
            .expect(1)
            .mount(&server)
            .await;
        let path = PathBuf::from("/onedrive/dir/empty.txt");
        let target = backend
            .prepare_transfer_overwrite(&path)
            .await?
            .expect("overwrite target");
        let mut writer = target.begin_sized(0).await?;
        writer.finish().await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn personal_overwrite_commits_with_metadata_put_and_if_match() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"personal","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":3,"eTag":"\"etag-1\"",
                "file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let upload_url = format!("{}/upload-personal-overwrite", server.uri());
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/item-1/createUploadSession"))
            .and(header("if-match", "\"etag-1\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-personal-overwrite"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/me/drive/root:/dir/file.txt"))
            .and(header("if-match", "\"etag-1\""))
            .and(body_string_contains("@microsoft.graph.sourceUrl"))
            .and(body_string_contains(
                "\"@microsoft.graph.conflictBehavior\":\"replace\"",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":4
            })))
            .expect(1)
            .mount(&server)
            .await;
        let path = PathBuf::from("/onedrive/dir/file.txt");
        let target = backend
            .prepare_transfer_overwrite(&path)
            .await?
            .expect("overwrite target");
        let mut writer = target.begin_sized(4).await?;
        writer.write_chunk(b"new!").await?;
        writer.finish().await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn sharepoint_library_upload_uses_drive_id_and_commits() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/sites"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"site-a","displayName":"Marketing","webUrl":"https://contoso.sharepoint.com/sites/marketing"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sites/site-a/drives"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"drive-docs","name":"Documents","driveType":"documentLibrary"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drives/drive-docs/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"root-id","name":"root","folder":{},
                "lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        let upload_url = format!("{}/upload-sharepoint", server.uri());
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-docs/items/root-id:/file.bin:/createUploadSession",
            ))
            .and(body_string_contains("conflictBehavior"))
            .and(body_string_contains("\"deferCommit\":true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-sharepoint"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-sharepoint"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id":"uploaded","name":"file.bin","size":3
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut session = backend.begin_transfer_session().expect("onedrive session");
        let cancel = CancellationToken::new();
        let path = PathBuf::from("/sites/marketing/documents/file.bin");
        let mut writer = session.begin_write(&path, 3, &cancel).await?;
        writer.write_chunk(b"abc").await?;
        writer.finish().await?;
        server.verify().await;
        session.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_upload_to_onedrive() -> Result<()> {
        use crate::core::local::LocalBackend;
        use crate::core::transfer::transfer;
        use std::sync::Arc;
        let dir = tempfile::tempdir()?;
        let server = MockServer::start().await;
        let backend = Arc::new(test_backend(&server.uri()));
        let source = dir.path().join("file.txt");
        std::fs::write(&source, b"first")?;
        let upload_url = format!("{}/upload-coordinator", server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/out"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"out-id","name":"out","folder":{},
                "lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/out:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/drives/drive-me/items/out-id:/file.txt:/createUploadSession",
            ))
            .and(body_string_contains("conflictBehavior"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": upload_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-coordinator"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-coordinator"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id":"uploaded","name":"file.txt","size":5
            })))
            .expect(1)
            .mount(&server)
            .await;
        transfer(
            Arc::new(LocalBackend),
            backend as Arc<dyn StorageBackend>,
            vec![source],
            PathBuf::from("/onedrive/out"),
            false,
            OperationContext::new(CancellationToken::new()),
        )
        .await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_overwrite_to_onedrive() -> Result<()> {
        use crate::core::local::LocalBackend;
        use crate::core::transfer::{transfer_with_resolver, ConflictDecision, ConflictResolver};
        use std::sync::Arc;
        let dir = tempfile::tempdir()?;
        let server = MockServer::start().await;
        let backend = Arc::new(test_backend(&server.uri()));
        let source = dir.path().join("file.txt");
        std::fs::write(&source, b"second!!!")?;
        let overwrite_url = format!("{}/upload-coordinator-overwrite", server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"drive-me","driveType":"business","name":"OneDrive"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/out"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"out-id","name":"out","folder":{},
                "lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/out:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id":"item-1","name":"file.txt","size":5,"eTag":"\"etag-1\"",
                     "file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root:/out/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":5,"eTag":"\"etag-1\"",
                "file":{"hashes":{}},"lastModifiedDateTime":"2024-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drives/drive-me/items/item-1/createUploadSession"))
            .and(header("if-match", "\"etag-1\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": overwrite_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload-coordinator-overwrite"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload-coordinator-overwrite"))
            .and(header("content-length", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"item-1","name":"file.txt","size":9
            })))
            .expect(1)
            .mount(&server)
            .await;
        let resolver: ConflictResolver = Arc::new(|prompt| {
            Box::pin(async move {
                assert_eq!(prompt.conflicts.len(), 1);
                assert!(prompt.conflicts[0].can_overwrite);
                Ok(vec![ConflictDecision::Overwrite])
            })
        });
        transfer_with_resolver(
            Arc::new(LocalBackend),
            backend as Arc<dyn StorageBackend>,
            vec![source],
            PathBuf::from("/onedrive/out"),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn transient_backoff_expires_and_retries() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_mock = Arc::clone(&calls);
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(move |_: &wiremock::Request| {
                if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(500)
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "access_token":"retry-access",
                        "refresh_token":"refresh-2",
                        "expires_in":3600
                    }))
                }
            })
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend =
            OneDriveBackend::new(old, auth, Some(token_path)).with_refresh_backoff_secs(1);
        let first = backend.get_valid_token().await.expect_err("first failure");
        assert!(first.to_string().contains("500"));
        let suppressed = backend
            .get_valid_token()
            .await
            .expect_err("suppressed before backoff");
        assert!(suppressed.to_string().contains("500"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(backend.get_valid_token().await?, "retry-access");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn external_token_change_during_refresh_is_not_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = expired_token(Some("refresh-1"));
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_json(serde_json::json!({
                        "access_token":"stale-refresh-access",
                        "refresh_token":"stale-refresh",
                        "expires_in":3600
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path.clone()));
        let timed_out =
            tokio::time::timeout(Duration::from_millis(10), backend.get_valid_token()).await;
        assert!(timed_out.is_err());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if !server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let external = TokenData {
            access_token: "external-access".to_string(),
            refresh_token: Some("external-refresh".to_string()),
            expiry: Some(Utc::now() + chrono::Duration::hours(1)),
        };
        save_token(&token_path, &external)?;
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert_eq!(backend.get_valid_token().await?, "external-access");
        assert_eq!(load_token(&token_path)?.access_token, "external-access");
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn expiry_none_does_not_refresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token.json");
        let old = TokenData {
            access_token: "no-expiry-access".to_string(),
            refresh_token: Some("refresh-1".to_string()),
            expiry: None,
        };
        save_token(&token_path, &old)?;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let auth = test_auth_client_with_token_url(format!("{}/token", server.uri()));
        let backend = OneDriveBackend::new(old, auth, Some(token_path));
        assert_eq!(backend.get_valid_token().await?, "no-expiry-access");
        server.verify().await;
        Ok(())
    }
}
