use super::{FileInfo, FileKind, FileMetadata, StorageBackend};
use anyhow::Result;
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::fs;

pub struct LocalBackend;

#[async_trait]
impl StorageBackend for LocalBackend {
    fn supports_local_watch(&self) -> bool {
        true
    }

    async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        log::debug!("Listing directory: {:?}", path);
        let mut entries = Vec::new();
        let mut read_dir = match fs::read_dir(path).await {
            Ok(rd) => rd,
            Err(e) => {
                log::error!("Failed to read directory {:?}: {}", path, e);
                return Err(e.into());
            }
        };

        while let Some(entry) = match read_dir.next_entry().await {
            Ok(e) => e,
            Err(e) => {
                log::error!("next_entry failed in {:?}: {}", path, e);
                return Err(e.into());
            }
        } {
            log::debug!("Processing entry: {:?}", entry.path());
            let metadata = match self.get_metadata(&entry.path()).await {
                Ok(m) => m,
                Err(e) => {
                    log::warn!("Skipping entry due to metadata error for {:?}: {}", entry.path(), e);
                    continue; // Skip instead of failing the whole listing
                }
            };
            entries.push(metadata);
        }

        Ok(entries)
    }

    async fn get_file_info(&self, path: &PathBuf) -> Result<FileInfo> {
        #[cfg(unix)]
        {
            let path = path.clone();
            tokio::task::spawn_blocking(move || local_file_info(&path)).await?
        }
        #[cfg(not(unix))]
        {
            let meta = self.get_metadata(path).await?;
            Ok(FileInfo::from_metadata(&meta))
        }
    }

    async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let metadata = match fs::symlink_metadata(path).await {
            Ok(m) => m,
            Err(e) => {
                log::error!("fs::symlink_metadata failed for {:?}: {}", path, e);
                return Err(e.into());
            }
        };
        let is_symlink = metadata.file_type().is_symlink();
        let is_dir = if is_symlink {
            // For symlinks, we might want to know if the target is a directory
            fs::metadata(path).await.map(|m| m.is_dir()).unwrap_or(false)
        } else {
            metadata.is_dir()
        };
        let size = metadata.len();
        let modified = metadata.modified().ok().map(|t| t.into());

        Ok(FileMetadata {
            path: path.clone(),
            size,
            is_dir,
            is_symlink,
            modified,
            hash: None,
        })
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        let content = fs::read(path).await?;
        let hash = blake3::hash(&content).to_string();
        Ok(hash)
    }

    async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
        Ok(fs::read(path).await?)
    }

    async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut buffer = vec![0; length as usize];
        let n = file.read(&mut buffer).await?;
        buffer.truncate(n);
        Ok(buffer)
    }

    async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
        fs::write(path, data).await?;
        Ok(())
    }

    async fn delete_file(&self, path: &PathBuf) -> Result<()> {
        fs::remove_file(path).await?;
        Ok(())
    }
}

#[cfg(unix)]
fn resolve_user_name(uid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut passwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || passwd.pw_name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(passwd.pw_name) }.to_str().ok()?;
        return if name.is_empty() { None } else { Some(name.to_string()) };
    }
}

#[cfg(unix)]
fn resolve_group_name(gid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                &mut group,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || group.gr_name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(group.gr_name) }.to_str().ok()?;
        return if name.is_empty() { None } else { Some(name.to_string()) };
    }
}

#[cfg(unix)]
fn local_file_info(path: &std::path::Path) -> Result<FileInfo> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => return Err(error.into()),
    };
    let file_type = meta.file_type();
    let kind = if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_dir() {
        FileKind::Directory
    } else if file_type.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    let uid = meta.uid();
    let gid = meta.gid();
    let symlink_target = if kind == FileKind::Symlink {
        std::fs::read_link(path).ok()
    } else {
        None
    };
    Ok(FileInfo {
        path: path.to_path_buf(),
        kind,
        size: if kind == FileKind::Directory { None } else { Some(meta.len()) },
        mode: Some(meta.mode()),
        uid: Some(uid),
        gid: Some(gid),
        owner: resolve_user_name(uid),
        group: resolve_group_name(gid),
        nlink: Some(meta.nlink()),
        inode: Some(meta.ino()),
        blocks: Some(meta.blocks()),
        modified: chrono::DateTime::<chrono::Utc>::from_timestamp(meta.mtime(), meta.mtime_nsec() as u32),
        accessed: chrono::DateTime::<chrono::Utc>::from_timestamp(meta.atime(), meta.atime_nsec() as u32),
        changed: chrono::DateTime::<chrono::Utc>::from_timestamp(meta.ctime(), meta.ctime_nsec() as u32),
        symlink_target,
        hash: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn test_local_backend_list_directory() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.txt");
        let mut file = fs::File::create(&file_path).await?;
        file.write_all(b"hello").await?;

        let backend = LocalBackend;
        let entries = backend.list_directory(&dir.path().to_path_buf()).await?;

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, file_path);
        assert_eq!(entries[0].size, 5);
        assert!(!entries[0].is_dir);
        assert!(!entries[0].is_symlink);

        Ok(())
    }

    #[tokio::test]
    async fn test_local_backend_file_operations() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("ops.txt");
        let backend = LocalBackend;
        backend.write_file(&file_path, b"0123456789").await?;
        let meta = backend.get_metadata(&file_path).await?;
        assert_eq!(meta.size, 10);
        assert!(!meta.is_dir);
        assert_eq!(backend.read_range(&file_path, 2, 4).await?, b"2345");
        backend.delete_file(&file_path).await?;
        assert!(!file_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_local_backend_calculate_hash() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test_hash.txt");
        {
            let mut file = fs::File::create(&file_path).await?;
            file.write_all(b"hello").await?;
            file.flush().await?;
        }

        let backend = LocalBackend;
        let hash = backend.calculate_hash(&file_path).await?;
        assert_eq!(hash, blake3::hash(b"hello").to_string());

        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn test_local_backend_file_info() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir()?;
        let file = dir.path().join("info.txt");
        std::fs::write(&file, b"hello")?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640))?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link)?;
        let backend = LocalBackend;
        let info = backend.get_file_info(&file).await?;
        assert_eq!(info.kind, super::FileKind::File);
        assert_eq!(info.size, Some(5));
        assert_eq!(info.mode.map(|m| m & 0o777), Some(0o640));
        assert!(info.uid.is_some());
        assert!(info.gid.is_some());
        assert!(info.nlink.is_some());
        assert!(info.inode.is_some());
        assert!(info.modified.is_some());
        assert!(info.accessed.is_some());
        assert!(info.changed.is_some());
        assert!(info.symlink_target.is_none());
        let link_info = backend.get_file_info(&link).await?;
        assert_eq!(link_info.kind, super::FileKind::Symlink);
        assert_eq!(link_info.symlink_target.as_deref(), Some(file.as_path()));
        let dir_info = backend.get_file_info(&dir.path().to_path_buf()).await?;
        assert_eq!(dir_info.kind, super::FileKind::Directory);
        assert_eq!(dir_info.size, None);
        Ok(())
    }

}
