use crate::core::{BackendInstanceId, StorageBackend, StorageLocation};
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub type FileLocationId = BackendInstanceId;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileRef {
    pub location: FileLocationId,
    pub scope_id: String,
    pub path: PathBuf,
}

impl FileRef {
    pub fn from_backend(
        location: FileLocationId,
        backend: &dyn StorageBackend,
        path: impl Into<PathBuf>,
    ) -> Self {
        let path = path.into();
        let scope_id = backend.scope_id_for_path(&path);
        Self {
            location,
            scope_id,
            path,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    Blake3,
}

impl HashAlgorithm {
    pub fn label(self) -> &'static str {
        match self {
            HashAlgorithm::Blake3 => "blake3",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ContentHash {
    pub algorithm: HashAlgorithm,
    pub value: String,
}

impl ContentHash {
    pub fn blake3(value: impl Into<String>) -> Self {
        Self {
            algorithm: HashAlgorithm::Blake3,
            value: value.into(),
        }
    }

    pub fn short(&self) -> &str {
        let end = self.value.len().min(8);
        &self.value[..end]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone)]
pub struct RegisteredLocation {
    pub id: FileLocationId,
    pub backend: Arc<dyn StorageBackend>,
    pub label: String,
}

#[derive(Clone, Default)]
pub struct LocationRegistry {
    locations: HashMap<FileLocationId, RegisteredLocation>,
}

impl LocationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(
        &mut self,
        id: FileLocationId,
        backend: Arc<dyn StorageBackend>,
        label: impl Into<String>,
    ) {
        self.locations.insert(
            id,
            RegisteredLocation {
                id,
                backend,
                label: label.into(),
            },
        );
    }

    pub fn get(&self, location: FileLocationId) -> Option<&RegisteredLocation> {
        self.locations.get(&location)
    }

    pub fn resolve(&self, file: &FileRef) -> Option<&RegisteredLocation> {
        self.get(file.location)
    }

    pub fn label(&self, location: FileLocationId) -> Option<&str> {
        self.get(location).map(|entry| entry.label.as_str())
    }

    pub fn storage_location(&self, file: &FileRef) -> Result<StorageLocation> {
        let location = self
            .resolve(file)
            .ok_or_else(|| anyhow::anyhow!("Backend location {} is unavailable", file.location))?;
        StorageLocation::new(file.location, location.backend.as_ref(), file.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;

    #[test]
    fn content_hash_short_and_registry_lookup() -> Result<()> {
        let hash = ContentHash::blake3("0123456789abcdef");
        assert_eq!(hash.short(), "01234567");
        assert_eq!(hash.algorithm.label(), "blake3");

        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let mut registry = LocationRegistry::new();
        registry.insert(7, Arc::clone(&backend), "Local");
        let file = FileRef::from_backend(7, backend.as_ref(), PathBuf::from("/tmp/a.txt"));
        assert_eq!(file.location, 7);
        assert!(registry.get(7).is_some());
        assert_eq!(registry.label(7), Some("Local"));
        let resolved = registry.resolve(&file).expect("registered location");
        assert_eq!(resolved.id, 7);
        let storage = registry.storage_location(&file)?;
        assert_eq!(storage.backend_instance_id, 7);
        assert_eq!(storage.path, file.path);

        let missing = FileRef {
            location: 99,
            scope_id: String::new(),
            path: PathBuf::from("/tmp/missing"),
        };
        assert!(registry.resolve(&missing).is_none());
        assert!(registry.storage_location(&missing).is_err());
        Ok(())
    }
}
