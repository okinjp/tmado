use super::{FileMetadata, StorageBackend};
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

pub fn default_token_path() -> PathBuf {
    crate::core::expand_path(&PathBuf::from("~/.cache/dd4x/onedrive_token.json"))
}

pub fn save_token(path: &std::path::Path, token: &TokenData) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(token)?;
    std::fs::write(path, content)?;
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

    pub fn create_client(client_id: &str, tenant_id: &str, redirect_uri: &str) -> BasicClient {
        let auth_url = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/authorize", tenant_id);
        let token_url = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/token", tenant_id);
        let device_auth_url = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/devicecode", tenant_id);

        BasicClient::new(
            ClientId::new(client_id.to_string()),
            None,
            AuthUrl::new(auth_url).unwrap(),
            Some(TokenUrl::new(token_url).unwrap()),
        )
        .set_device_authorization_url(DeviceAuthorizationUrl::new(device_auth_url).unwrap())
        .set_redirect_uri(RedirectUrl::new(redirect_uri.to_string()).unwrap())
    }

    pub async fn authenticate_device_flow(client: &BasicClient) -> Result<TokenData> {
        let device_auth_res: oauth2::StandardDeviceAuthorizationResponse = client
            .exchange_device_code()?
            .add_scope(oauth2::Scope::new("files.readwrite.all".to_string()))
            .add_scope(oauth2::Scope::new("offline_access".to_string()))
            .request_async(oauth2::reqwest::async_http_client)
            .await?;

        eprintln!(
            "Browse to: {}\nAnd enter code: {}",
            device_auth_res.verification_uri().to_string(),
            device_auth_res.user_code().secret().to_string()
        );

        let token_res = client
            .exchange_device_access_token(&device_auth_res)
            .request_async(oauth2::reqwest::async_http_client, tokio::time::sleep, None)
            .await?;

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
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_list_directory() -> Result<()> {
        let server = MockServer::start().await;
        let token_data = TokenData {
            access_token: "test_access".to_string(),
            refresh_token: Some("test_refresh".to_string()),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let auth_client = auth::create_client("id", "common", "http://localhost");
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
        let auth_client = auth::create_client("id", "common", "http://localhost");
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
        let auth_client = auth::create_client("id", "common", "http://localhost");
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
}
