use super::{FileMetadata, StorageBackend};
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use serde::{Deserialize, Serialize};
use reqwest::Client;
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, ClientId, ClientSecret, DeviceAuthorizationUrl, RedirectUrl, TokenUrl,
};

pub struct OneDriveBackend {
    client: Client,
    access_token: String,
}

impl OneDriveBackend {
    pub fn new(access_token: String) -> Self {
        Self {
            client: Client::new(),
            access_token,
        }
    }
}

#[async_trait]
impl StorageBackend for OneDriveBackend {
    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let drive_path = if path.to_string_lossy() == "/" || path.to_string_lossy() == "" {
            "/drive/root/children".to_string()
        } else {
            format!("/drive/root:{}:/children", path.to_string_lossy())
        };

        let url = format!("https://graph.microsoft.com/v1.0{}", drive_path);
        let response = self.client
            .get(url)
            .bearer_auth(&self.access_token)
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
        let url = format!("https://graph.microsoft.com/v1.0/drive/root:{}", path.to_string_lossy());
        let item = self.client
            .get(url)
            .bearer_auth(&self.access_token)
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
        let url = format!("https://graph.microsoft.com/v1.0/drive/root:{}:/content", path.to_string_lossy());
        let response = self.client
            .get(url)
            .bearer_auth(&self.access_token)
            .send()
            .await?;
        
        Ok(response.bytes().await?.to_vec())
    }

    async fn delete_file(&self, _path: &PathBuf) -> Result<()> {
        // Implementation for Microsoft Graph API deletion
        todo!()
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

    const CLIENT_ID: &str = "YOUR_CLIENT_ID"; // Placeholder
    const AUTH_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
    const TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
    const DEVICE_AUTH_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/devicecode";

    pub fn create_client() -> BasicClient {
        BasicClient::new(
            ClientId::new(CLIENT_ID.to_string()),
            None,
            AuthUrl::new(AUTH_URL.to_string()).unwrap(),
            Some(TokenUrl::new(TOKEN_URL.to_string()).unwrap()),
        )
        .set_device_authorization_url(DeviceAuthorizationUrl::new(DEVICE_AUTH_URL.to_string()).unwrap())
    }
}
