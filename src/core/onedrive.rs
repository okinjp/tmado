use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileMetadata, MoveOptions,
    OperationContext, StorageBackend,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use serde::{Deserialize, Serialize};
use reqwest::Client;
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, ClientId, DeviceAuthorizationUrl, RedirectUrl, TokenUrl,
};

use std::sync::{Arc, RwLock};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenData {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expiry: Option<chrono::DateTime<chrono::Utc>>,
}

pub fn default_token_path() -> Option<PathBuf> {
    crate::core::paths::token_path()
}

pub fn save_token(path: &std::path::Path, token: &TokenData) -> Result<()> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(token)?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        file.write_all(content.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{}\n", content))?;
    }
    Ok(())
}

pub fn load_token(path: &std::path::Path) -> Result<TokenData> {
    let content = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&content)?)
}

pub struct OneDriveBackend {
    client: Client,
    token_data: Arc<RwLock<TokenData>>,
    auth_client: BasicClient,
    token_path: Option<PathBuf>,
    base_url: String,
}

impl OneDriveBackend {
    pub fn new(token_data: TokenData, auth_client: BasicClient, token_path: Option<PathBuf>) -> Self {
        Self {
            client: Client::new(),
            token_data: Arc::new(RwLock::new(token_data)),
            auth_client,
            token_path,
            base_url: "https://graph.microsoft.com/v1.0".to_string(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(mut self, url: String) -> Self {
        self.base_url = url;
        self
    }

    fn normalize_remote_path(path: &std::path::Path) -> String {
        let path_str = path.to_string_lossy();
        let trimmed = path_str.trim_matches('/');
        if trimmed.is_empty() {
            String::new()
        } else {
            format!("/{}", trimmed)
        }
    }

    fn child_path(base: &std::path::Path, name: &str) -> PathBuf {
        if base.as_os_str().is_empty() || base == std::path::Path::new("/") {
            PathBuf::from(name)
        } else {
            base.join(name)
        }
    }

    async fn ensure_success(response: reqwest::Response, action: &str) -> Result<reqwest::Response> {
        if response.status().is_success() {
            Ok(response)
        } else {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("OneDrive {} failed: {} - {}", action, status, text)
        }
    }

    fn item_url(&self, path: &std::path::Path) -> String {
        let normalized = Self::normalize_remote_path(path);
        if normalized.is_empty() {
            format!("{}/drive/root", self.base_url)
        } else {
            format!("{}/drive/root:{}", self.base_url, normalized)
        }
    }

    fn parent_and_name(path: &std::path::Path) -> Result<(std::path::PathBuf, String)> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| anyhow::anyhow!("OneDrive path has no item name: {}", path.display()))?;
        let parent = path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("/"));
        Ok((parent, name))
    }

    fn parent_reference(&self, parent: &std::path::Path) -> String {
        let normalized = Self::normalize_remote_path(parent);
        format!("/drive/root:{}", normalized)
    }

    async fn item_exists(&self, path: &std::path::Path) -> Result<bool> {
        match self.get_metadata(&path.to_path_buf()).await {
            Ok(_) => Ok(true),
            Err(error) => {
                let text = format!("{:#}", error);
                if text.contains("404") {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn create_dir_inner(&self, path: &std::path::Path, recursive: bool) -> Result<()> {
        let (_, _) = Self::parent_and_name(path)?;
        let mut targets: Vec<std::path::PathBuf> = Vec::new();
        if recursive {
            let mut current = std::path::PathBuf::new();
            for component in path.components() {
                match component {
                    std::path::Component::RootDir => current.push("/"),
                    std::path::Component::Normal(part) => {
                        current.push(part);
                        targets.push(current.clone());
                    }
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        current.push("..");
                        targets.push(current.clone());
                    }
                    std::path::Component::Prefix(_) => {}
                }
            }
        }
        if targets.is_empty() {
            targets.push(path.to_path_buf());
        }
        let token = self.get_valid_token().await?;
        for target in targets {
            if target != path && self.item_exists(&target).await? {
                continue;
            }
            let (parent, name) = Self::parent_and_name(&target)?;
            let parent_norm = Self::normalize_remote_path(&parent);
            let url = if parent_norm.is_empty() {
                format!("{}/drive/root/children", self.base_url)
            } else {
                format!("{}/drive/root:{}:/children", self.base_url, parent_norm)
            };
            let response = self.client
                .post(url)
                .bearer_auth(token.clone())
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

    async fn copy_or_move(
        &self,
        src: &std::path::Path,
        dest: &std::path::Path,
        move_item: bool,
        overwrite: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        ctx.check_cancel()?;
        if src == dest {
            return Ok(());
        }
        if self.item_exists(dest).await? {
            if !overwrite {
                anyhow::bail!("Destination already exists: {}", dest.display());
            }
            let token = self.get_valid_token().await?;
            let dest_url = self.item_url(dest);
            let response = self.client
                .delete(dest_url)
                .bearer_auth(token)
                .send()
                .await?;
            Self::ensure_success(response, "delete existing destination").await?;
        }
        let (parent, name) = Self::parent_and_name(dest)?;
        let parent_ref = self.parent_reference(&parent);
        let token = self.get_valid_token().await?;
        let src_url = self.item_url(src);
        if move_item {
            let response = self.client
                .patch(src_url)
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "name": name,
                    "parentReference": { "path": parent_ref }
                }))
                .send()
                .await?;
            Self::ensure_success(response, "move item").await?;
            ctx.report(1, 1, format!("Moving {}", src.display()));
            return Ok(());
        }
        let response = self.client
            .post(format!("{}/copy", src_url))
            .bearer_auth(token.clone())
            .json(&serde_json::json!({
                "name": name,
                "parentReference": { "path": parent_ref }
            }))
            .send()
            .await?;
        let monitor = response.headers().get("location").and_then(|v| v.to_str().ok()).map(|v| v.to_string());
        let response = Self::ensure_success(response, "copy item").await?;
        if let Some(monitor_url) = monitor {
            for attempt in 0..600u32 {
                ctx.check_cancel()?;
                let status_resp = self.client
                    .get(&monitor_url)
                    .bearer_auth(&token)
                    .send()
                    .await?;
                let status = status_resp.status();
                let body = status_resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!("OneDrive copy monitor failed: {} - {}", status, body);
                }
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
                    match json.get("status").and_then(|v| v.as_str()).unwrap_or("") {
                        "completed" => break,
                        "failed" => anyhow::bail!("OneDrive copy failed: {}", body),
                        _ => {}
                    }
                }
                if attempt == 599 {
                    anyhow::bail!("OneDrive copy did not complete in time");
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        ctx.report(1, 1, format!("Copying {}", src.display()));
        let _ = response;
        Ok(())
    }

    async fn get_valid_token(&self) -> Result<String> {
        let (access_token, refresh_token, expiry) = {
            let data = self.token_data.read().unwrap();
            (data.access_token.clone(), data.refresh_token.clone(), data.expiry)
        };

        if let Some(exp) = expiry {
            if exp > chrono::Utc::now() + chrono::Duration::minutes(5) {
                return Ok(access_token);
            }
        } else {
            return Ok(access_token);
        }

        if let Some(refresh) = refresh_token {
            use oauth2::TokenResponse;
            let token_res = self.auth_client
                .exchange_refresh_token(&oauth2::RefreshToken::new(refresh))
                .request_async(oauth2::reqwest::async_http_client)
                .await
                .context("Failed to refresh token")?;

            let new_access = token_res.access_token().secret().to_string();
            let new_refresh = token_res.refresh_token().map(|r| r.secret().to_string());
            let new_expiry = token_res
                .expires_in()
                .and_then(|d| chrono::Duration::from_std(d).ok())
                .map(|d| chrono::Utc::now() + d);

            let new_data = TokenData {
                access_token: new_access.clone(),
                refresh_token: new_refresh.or({
                    let data = self.token_data.read().unwrap();
                    data.refresh_token.clone()
                }),
                expiry: new_expiry,
            };

            {
                let mut data = self.token_data.write().unwrap();
                *data = new_data.clone();
            }

            if let Some(ref path) = self.token_path {
                if let Err(error) = save_token(path, &new_data) {
                    log::warn!("Failed to save refreshed OneDrive token to {:?}: {}", path, error);
                }
            }

            Ok(new_access)
        } else {
            anyhow::bail!("OneDrive access token expired and no refresh token is available")
        }
    }
}

#[async_trait]
impl StorageBackend for OneDriveBackend {
    fn scope_id(&self) -> String {
        "od://".to_string()
    }

    fn preview_policy(&self) -> super::PreviewPolicy {
        super::PreviewPolicy::Remote
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let drive_path = if normalized.is_empty() {
            "/drive/root/children".to_string()
        } else {
            format!("/drive/root:{}:/children", normalized)
        };

        let url = format!("{}{}", self.base_url, drive_path);
        let response = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?;
        let response = Self::ensure_success(response, "list directory").await?;
        let response = response.json::<GraphChildrenResponse>().await?;

        let mut entries = Vec::new();
        for item in response.value {
            entries.push(FileMetadata {
                path: Self::child_path(path, &item.name),
                size: item.size,
                is_dir: item.folder.is_some(),
                is_symlink: false, // OneDrive entries are not typically symlinks in this API
                modified: Some(item.last_modified_date_time),
                hash: item.file.and_then(|f| f.hashes.sha1_hash),
            });
        }

        Ok(entries)
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let url = if normalized.is_empty() {
            format!("{}/drive/root", self.base_url)
        } else {
            format!("{}/drive/root:{}", self.base_url, normalized)
        };
        let response = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?;
        let response = Self::ensure_success(response, "get metadata").await?;
        let item = response.json::<GraphItem>().await?;

        Ok(FileMetadata {
            path: path.clone(),
            size: item.size,
            is_dir: item.folder.is_some(),
            is_symlink: false,
            modified: Some(item.last_modified_date_time),
            hash: item.file.and_then(|f| f.hashes.sha1_hash),
        })
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let meta = self.get_metadata(path).await?;
        meta.hash.context("OneDrive item has no hash")
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let url = format!("{}/drive/root:{}:/content", self.base_url, normalized);
        let response = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?;
        let response = Self::ensure_success(response, "read file").await?;
        
        Ok(response.bytes().await?.to_vec())
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let url = format!("{}/drive/root:{}:/content", self.base_url, normalized);
        let range_header = format!("bytes={}-{}", offset, offset.saturating_add(length.saturating_sub(1)));
        let response = self.client
            .get(url)
            .header("Range", range_header)
            .bearer_auth(token)
            .send()
            .await?;
        let response = Self::ensure_success(response, "read file range").await?;
        Ok(response.bytes().await?.to_vec())
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let url = format!("{}/drive/root:{}:/content", self.base_url, normalized);
        let response = self.client
            .put(url)
            .bearer_auth(token)
            .body(data.to_vec())
            .send()
            .await?;
        Self::ensure_success(response, "write file").await?;
        Ok(())
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let token = self.get_valid_token().await?;
        let normalized = Self::normalize_remote_path(path);
        let url = format!("{}/drive/root:{}", self.base_url, normalized);
        let response = self.client
            .delete(url)
            .bearer_auth(token)
            .send()
            .await?;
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
                    anyhow::bail!("Directory delete requires recursive mode: {}", path.display());
                }
            }
        }
        let token = self.get_valid_token().await?;
        let response = self.client
            .delete(self.item_url(path))
            .bearer_auth(token)
            .send()
            .await?;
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
        self.copy_or_move(src, dest, false, options.overwrite, ctx).await
    }

    async fn move_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &MoveOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        self.copy_or_move(src, dest, true, options.overwrite, ctx).await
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
struct GraphChildrenResponse {
    value: Vec<GraphItem>,
}

#[derive(Deserialize)]
struct GraphItem {
    name: String,
    size: u64,
    folder: Option<serde_json::Value>,
    file: Option<GraphFile>,
    #[serde(rename = "lastModifiedDateTime")]
    last_modified_date_time: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize)]
struct GraphFile {
    hashes: GraphHashes,
}

#[derive(Deserialize)]
struct GraphHashes {
    #[serde(rename = "sha1Hash")]
    sha1_hash: Option<String>,
}

pub mod auth {
    use super::*;
    use oauth2::TokenResponse;

    pub fn create_client(
        client_id: &str,
        tenant_id: &str,
        redirect_uri: Option<&str>,
    ) -> Result<BasicClient> {
        let tenant_id = tenant_id.trim();
        if tenant_id.is_empty() {
            anyhow::bail!("OneDrive tenant_id is not configured");
        }
        let auth_url = AuthUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/authorize",
            tenant_id
        ))
        .map_err(|error| anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error))?;
        let token_url = TokenUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
            tenant_id
        ))
        .map_err(|error| anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error))?;
        let device_auth_url = DeviceAuthorizationUrl::new(format!(
            "https://login.microsoftonline.com/{}/oauth2/v2.0/devicecode",
            tenant_id
        ))
        .map_err(|error| anyhow::anyhow!("Invalid OneDrive tenant_id '{}': {}", tenant_id, error))?;

        let mut client = BasicClient::new(
            ClientId::new(client_id.to_string()),
            None,
            auth_url,
            Some(token_url),
        )
        .set_device_authorization_url(device_auth_url);

        if let Some(uri) = redirect_uri.map(str::trim).filter(|value| !value.is_empty()) {
            let redirect = RedirectUrl::new(uri.to_string()).map_err(|error| {
                anyhow::anyhow!("Invalid [storage.onedrive] redirect_uri '{}': {}", uri, error)
            })?;
            client = client.set_redirect_uri(redirect);
        }
        Ok(client)
    }

    pub async fn authenticate_device_flow(client: &BasicClient) -> Result<TokenData> {
        let device_auth_res: oauth2::StandardDeviceAuthorizationResponse = client
            .exchange_device_code()?
            .add_scope(oauth2::Scope::new("files.readwrite.all".to_string()))
            .add_scope(oauth2::Scope::new("offline_access".to_string()))
            .request_async(oauth2::reqwest::async_http_client)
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
            device_auth_res.verification_uri().to_string(),
            expires_minutes,
            device_auth_res.user_code().secret().to_string()
        );

        let token_res = client
            .exchange_device_access_token(&device_auth_res)
            .request_async(oauth2::reqwest::async_http_client, tokio::time::sleep, None)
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
                .map(|d| chrono::Utc::now() + d),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_list_directory() -> Result<()> {
        let server = MockServer::start().await;
        let token_data = TokenData {
            access_token: "test_access".to_string(),
            refresh_token: Some("test_refresh".to_string()),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let auth_client = auth::create_client("id", "common", None)?;
        let backend = OneDriveBackend::new(token_data, auth_client, None).with_base_url(server.uri());

        let response_body = serde_json::json!({
            "value": [
                {
                    "name": "file1.txt",
                    "size": 100,
                    "file": { "hashes": { "sha1Hash": "hash1" } },
                    "lastModifiedDateTime": "2024-01-01T00:00:00Z"
                }
            ]
        });

        Mock::given(method("GET"))
            .and(path("/drive/root/children"))
            .and(header("Authorization", "Bearer test_access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .mount(&server)
            .await;

        let entries = backend.list_directory(&PathBuf::from("/")).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.to_string_lossy(), "file1.txt");
        Ok(())
    }

    fn test_backend(server_uri: &str) -> OneDriveBackend {
        let token_data = TokenData {
            access_token: "test_access".to_string(),
            refresh_token: Some("test_refresh".to_string()),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let auth_client = auth::create_client("id", "common", None).unwrap();
        OneDriveBackend::new(token_data, auth_client, None).with_base_url(server_uri.to_string())
    }

    #[tokio::test]
    async fn test_list_subdirectory_builds_child_paths() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let response_body = serde_json::json!({
            "value": [
                {
                    "name": "child.txt",
                    "size": 10,
                    "file": { "hashes": { "sha1Hash": "h" } },
                    "lastModifiedDateTime": "2024-01-01T00:00:00Z"
                }
            ]
        });
        Mock::given(method("GET"))
            .and(path("/drive/root:/sub:/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .mount(&server)
            .await;

        let entries = backend.list_directory(&PathBuf::from("sub")).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.to_string_lossy(), "sub/child.txt");
        Ok(())
    }

    #[tokio::test]
    async fn test_read_file_propagates_http_error() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/drive/root:/missing.txt:/content"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let result = backend.read_file(&PathBuf::from("missing.txt")).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("404"));
        Ok(())
    }

    #[test]
    fn test_normalize_remote_path() {
        assert_eq!(OneDriveBackend::normalize_remote_path(std::path::Path::new("")), "");
        assert_eq!(OneDriveBackend::normalize_remote_path(std::path::Path::new("/")), "");
        assert_eq!(OneDriveBackend::normalize_remote_path(std::path::Path::new("foo/bar/")), "/foo/bar");
    }

    #[tokio::test]
    async fn test_get_metadata_write_and_delete() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        let item = serde_json::json!({
            "name": "file.txt",
            "size": 4,
            "file": { "hashes": { "sha1Hash": "abc" } },
            "lastModifiedDateTime": "2024-01-01T00:00:00Z"
        });
        Mock::given(method("GET"))
            .and(path("/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(item))
            .mount(&server)
            .await;
        let meta = backend.get_metadata(&PathBuf::from("dir/file.txt")).await?;
        assert_eq!(meta.path, PathBuf::from("dir/file.txt"));
        assert_eq!(meta.size, 4);
        assert_eq!(meta.hash.as_deref(), Some("abc"));

        Mock::given(method("PUT"))
            .and(path("/drive/root:/dir/file.txt:/content"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        backend.write_file(&PathBuf::from("dir/file.txt"), b"data").await?;

        Mock::given(method("DELETE"))
            .and(path("/drive/root:/dir/file.txt"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        backend.delete_file(&PathBuf::from("dir/file.txt")).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_list_directory_propagates_http_error() -> Result<()> {
        let server = MockServer::start().await;
        let backend = test_backend(&server.uri());
        Mock::given(method("GET"))
            .and(path("/drive/root/children"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&server)
            .await;
        let result = backend.list_directory(&PathBuf::from("/")).await;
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
            expiry: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        };
        save_token(&token_path, &token)?;
        let auth_client = auth::create_client("id", "common", None)?;
        let backend = OneDriveBackend::new(token, auth_client, Some(token_path));
        let result = backend.list_directory(&PathBuf::from("/")).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no refresh token"));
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
            expiry: Some(chrono::Utc::now()),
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
    #[tokio::test]
    async fn test_onedrive_backend_operations() -> Result<()> {
        let server = MockServer::start().await;
        let token_data = TokenData {
            access_token: "test_access".to_string(),
            refresh_token: None,
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let auth_client = auth::create_client("id", "common", None)?;
        let backend = OneDriveBackend::new(token_data, auth_client, None).with_base_url(server.uri());
        let caps = backend.capabilities();
        assert!(!caps.shell && !caps.elevation && !caps.chmod && !caps.chown);
        assert!(caps.create_dir && caps.copy && caps.move_items && caps.rename && caps.recursive_delete);
        assert_eq!(backend.kind(), BackendKind::OneDrive);
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());

        // mkdir (non-recursive).
        Mock::given(method("POST"))
            .and(path("/drive/root/children"))
            .and(body_string_contains("newdir"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id":"1"})))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .create_dir(&PathBuf::from("/newdir"), false)
            .await?;
        server.verify().await;

        // rename/move via PATCH.
        Mock::given(method("GET"))
            .and(path("/drive/root:/b.txt"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/root:/a.txt"))
            .and(body_string_contains("b.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"2"})))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .rename_entry(&PathBuf::from("/a.txt"), &PathBuf::from("/b.txt"), false)
            .await?;
        server.verify().await;

        // copy with async monitor polling.
        Mock::given(method("POST"))
            .and(path("/drive/root:/src.txt/copy"))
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
                &PathBuf::from("/src.txt"),
                &PathBuf::from("/dest.txt"),
                &CopyOptions { overwrite: false, recursive: true },
                &ctx,
            )
            .await?;
        server.verify().await;

        // recursive delete.
        Mock::given(method("DELETE"))
            .and(path("/drive/root:/dir"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        backend
            .delete_entry(&PathBuf::from("/dir"), true, &ctx)
            .await?;
        server.verify().await;

        // unsupported operations return an error.
        assert!(backend
            .set_mode(&PathBuf::from("/a.txt"), 0o600, false, &ctx)
            .await
            .is_err());
        assert!(backend
            .set_owner(&PathBuf::from("/a.txt"), Some("1000"), None, false, &ctx)
            .await
            .is_err());
        Ok(())
    }

}
