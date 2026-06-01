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
            let new_expiry = token_res.expires_in().map(|d| chrono::Utc::now() + chrono::Duration::from_std(d).unwrap());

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
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, serde_json::to_string(&new_data)?);
            }

            Ok(new_access)
        } else {
            Ok(access_token)
        }
    }
}

#[async_trait]
impl StorageBackend for OneDriveBackend {
    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let token = self.get_valid_token().await?;
        let drive_path = if path.to_string_lossy() == "/" || path.to_string_lossy() == "" {
            "/drive/root/children".to_string()
        } else {
            format!("/drive/root:{}:/children", path.to_string_lossy())
        };

        let url = format!("{}{}", self.base_url, drive_path);
        let response = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?
            .json::<GraphChildrenResponse>()
            .await?;

        let mut entries = Vec::new();
        for item in response.value {
            entries.push(FileMetadata {
                path: PathBuf::from(item.name),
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
        let url = format!("{}/drive/root:{}", self.base_url, path.to_string_lossy());
        let item = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?
            .json::<GraphItem>()
            .await?;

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
        let url = format!("{}/drive/root:{}:/content", self.base_url, path.to_string_lossy());
        let response = self.client
            .get(url)
            .bearer_auth(token)
            .send()
            .await?;
        
        Ok(response.bytes().await?.to_vec())
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        let token = self.get_valid_token().await?;
        let url = format!("{}/drive/root:{}:/content", self.base_url, path.to_string_lossy());
        let range_header = format!("bytes={}-{}", offset, offset + length - 1);
        let response = self.client
            .get(url)
            .header("Range", range_header)
            .bearer_auth(token)
            .send()
            .await?;
        
        Ok(response.bytes().await?.to_vec())
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        let token = self.get_valid_token().await?;
        let url = format!("{}/drive/root:{}:/content", self.base_url, path.to_string_lossy());
        let response = self.client
            .put(url)
            .bearer_auth(token)
            .body(data.to_vec())
            .send()
            .await?;
        
        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let text = response.text().await?;
            anyhow::bail!("Failed to upload file to OneDrive: {} - {}", status, text)
        }
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        let token = self.get_valid_token().await?;
        let url = format!("{}/drive/root:{}", self.base_url, path.to_string_lossy());
        let response = self.client
            .delete(url)
            .bearer_auth(token)
            .send()
            .await?;
        
        if response.status().is_success() || response.status() == reqwest::StatusCode::NO_CONTENT {
            Ok(())
        } else {
            let status = response.status();
            let text = response.text().await?;
            anyhow::bail!("Failed to delete file: {} - {}", status, text)
        }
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
            expiry: token_res.expires_in().map(|d| chrono::Utc::now() + chrono::Duration::from_std(d).unwrap()),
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
}
