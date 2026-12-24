use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileInfo, FileKind, FileMetadata, MoveOptions,
    OperationContext, StorageBackend,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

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
                    log::warn!(
                        "Skipping entry due to metadata error for {:?}: {}",
                        entry.path(),
                        e
                    );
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
            fs::metadata(path)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
        } else {
            metadata.is_dir()
        };
        let size = metadata.len();
        let modified = metadata.modified().ok().map(|t| t.into());

        Ok(FileMetadata {
            path: path.clone(),
            display_name: None,
            size,
            is_dir,
            is_symlink,
            modified,
            hash: None,
        })
    }

    async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
        self.hash_file_cancellable(path, CancellationToken::new())
            .await
    }

    async fn hash_file_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<String> {
        let mut file = fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            bail!("Not a regular file: {}", path.display());
        }
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            if cancel.is_cancelled() {
                bail!("Operation cancelled");
            }
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(hasher.finalize().to_string())
    }

    async fn file_contains(
        &self,
        path: &PathBuf,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if query.is_empty() {
            return Ok(true);
        }
        let mut file = fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            bail!("Not a regular file: {}", path.display());
        }
        let needle = query.as_bytes();
        let overlap = needle.len().saturating_sub(1);
        let mut tail = Vec::new();
        let mut buffer = vec![0u8; super::SEARCH_CHUNK_SIZE as usize];
        loop {
            if cancel.is_cancelled() {
                bail!("Operation cancelled");
            }
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                return Ok(false);
            }
            let chunk = &buffer[..n];
            if super::search_window_contains(&tail, chunk, needle) {
                return Ok(true);
            }
            super::update_search_tail(&mut tail, chunk, overlap);
        }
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

    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            shell: true,
            posix_metadata: cfg!(unix),
            create_dir: true,
            rename: true,
            copy: true,
            move_items: true,
            recursive_delete: true,
            chmod: cfg!(unix),
            chown: cfg!(unix),
            elevation: cfg!(unix),
        }
    }

    async fn create_dir(&self, path: &PathBuf, recursive: bool) -> Result<()> {
        if recursive {
            fs::create_dir_all(path).await?;
        } else {
            fs::create_dir(path).await?;
        }
        Ok(())
    }

    async fn rename_entry(&self, from: &PathBuf, to: &PathBuf, overwrite: bool) -> Result<()> {
        if from == to {
            return Ok(());
        }
        if path_is_same_or_descendant(to, from) {
            bail!(
                "Cannot move {} into itself or its descendant {}",
                from.display(),
                to.display()
            );
        }
        if !overwrite && fs::symlink_metadata(to).await.is_ok() {
            bail!("Destination already exists: {}", to.display());
        }
        if overwrite {
            if let Ok(meta) = fs::symlink_metadata(to).await {
                if meta.is_dir() {
                    fs::remove_dir_all(to).await?;
                } else {
                    fs::remove_file(to).await?;
                }
            }
        }
        fs::rename(from, to).await?;
        Ok(())
    }

    async fn delete_entry(
        &self,
        path: &PathBuf,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        let path = path.clone();
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut current = 0u64;
            remove_local_path(&path, recursive, &ctx, &mut current)
        })
        .await??;
        Ok(())
    }

    async fn copy_entry(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        options: &CopyOptions,
        ctx: &OperationContext,
    ) -> Result<()> {
        if path_is_same_or_descendant(dest, src) {
            bail!(
                "Cannot copy {} into itself or its descendant {}",
                src.display(),
                dest.display()
            );
        }
        let src = src.clone();
        let dest = dest.clone();
        let options = *options;
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut current = 0u64;
            copy_local_path(&src, &dest, &options, &ctx, &mut current)
        })
        .await??;
        Ok(())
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
        if path_is_same_or_descendant(dest, src) {
            bail!(
                "Cannot move {} into itself or its descendant {}",
                src.display(),
                dest.display()
            );
        }
        if !options.overwrite && fs::symlink_metadata(dest).await.is_ok() {
            bail!("Destination already exists: {}", dest.display());
        }
        if options.overwrite {
            if let Ok(meta) = fs::symlink_metadata(dest).await {
                if meta.is_dir() {
                    fs::remove_dir_all(dest).await?;
                } else {
                    fs::remove_file(dest).await?;
                }
            }
        }
        match fs::rename(src, dest).await {
            Ok(()) => Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                self.copy_entry(
                    src,
                    dest,
                    &CopyOptions {
                        overwrite: true,
                        recursive: true,
                    },
                    ctx,
                )
                .await?;
                self.delete_entry(src, true, ctx).await?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn set_mode(
        &self,
        path: &PathBuf,
        mode: u32,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            let path = path.clone();
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut current = 0u64;
                set_local_mode(&path, mode, recursive, &ctx, &mut current)
            })
            .await??;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (path, mode, recursive, ctx);
            bail!("chmod is not supported on this platform")
        }
    }

    async fn set_owner(
        &self,
        path: &PathBuf,
        owner: Option<&str>,
        group: Option<&str>,
        recursive: bool,
        ctx: &OperationContext,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            let path = path.clone();
            let owner = owner.map(|s| s.to_string());
            let group = group.map(|s| s.to_string());
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let uid = match owner.as_deref() {
                    Some(value) => Some(resolve_uid(value)?),
                    None => None,
                };
                let gid = match group.as_deref() {
                    Some(value) => Some(resolve_gid(value)?),
                    None => None,
                };
                let mut current = 0u64;
                set_local_owner(&path, uid, gid, recursive, &ctx, &mut current)
            })
            .await??;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (path, owner, group, recursive, ctx);
            bail!("chown is not supported on this platform")
        }
    }
}

#[cfg(unix)]
fn resolve_user_name(uid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
    loop {
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc =
            unsafe { libc::getpwuid_r(uid, &mut passwd, buf.as_mut_ptr(), buf.len(), &mut result) };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || passwd.pw_name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(passwd.pw_name) }.to_str().ok()?;
        return if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
    }
}

#[cfg(unix)]
fn resolve_group_name(gid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
    loop {
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc =
            unsafe { libc::getgrgid_r(gid, &mut group, buf.as_mut_ptr(), buf.len(), &mut result) };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || group.gr_name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(group.gr_name) }.to_str().ok()?;
        return if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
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
        size: if kind == FileKind::Directory {
            None
        } else {
            Some(meta.len())
        },
        mode: Some(meta.mode()),
        uid: Some(uid),
        gid: Some(gid),
        owner: resolve_user_name(uid),
        group: resolve_group_name(gid),
        nlink: Some(meta.nlink()),
        inode: Some(meta.ino()),
        blocks: Some(meta.blocks()),
        modified: chrono::DateTime::<chrono::Utc>::from_timestamp(
            meta.mtime(),
            meta.mtime_nsec() as u32,
        ),
        accessed: chrono::DateTime::<chrono::Utc>::from_timestamp(
            meta.atime(),
            meta.atime_nsec() as u32,
        ),
        changed: chrono::DateTime::<chrono::Utc>::from_timestamp(
            meta.ctime(),
            meta.ctime_nsec() as u32,
        ),
        symlink_target,
        hash: None,
    })
}

fn path_is_same_or_descendant(path: &std::path::Path, ancestor: &std::path::Path) -> bool {
    let absolute = |p: &std::path::Path| -> std::path::PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
                .join(p)
        }
    };
    absolute(path).starts_with(absolute(ancestor))
}

fn remove_local_path(
    path: &std::path::Path,
    recursive: bool,
    ctx: &OperationContext,
    current: &mut u64,
) -> Result<()> {
    ctx.check_cancel()?;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        if !recursive {
            bail!(
                "Directory delete requires recursive mode: {}",
                path.display()
            );
        }
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            remove_local_path(&entry.path(), true, ctx, current)?;
        }
        std::fs::remove_dir(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    *current = current.saturating_add(1);
    ctx.report(*current, 0, format!("Removing {}", path.display()));
    Ok(())
}

fn copy_local_path(
    src: &std::path::Path,
    dest: &std::path::Path,
    options: &CopyOptions,
    ctx: &OperationContext,
    current: &mut u64,
) -> Result<()> {
    ctx.check_cancel()?;
    let meta = std::fs::symlink_metadata(src)?;
    let file_type = meta.file_type();
    if file_type.is_dir() {
        if !options.recursive {
            bail!("Directory copy requires recursive mode: {}", src.display());
        }
        if let Ok(dest_meta) = std::fs::symlink_metadata(dest) {
            if !options.overwrite {
                bail!("Destination already exists: {}", dest.display());
            }
            if !dest_meta.is_dir() {
                if dest_meta.file_type().is_dir() {
                    std::fs::remove_dir_all(dest)?;
                } else {
                    std::fs::remove_file(dest)?;
                }
                std::fs::create_dir_all(dest)?;
            }
        } else {
            std::fs::create_dir_all(dest)?;
        }
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_local_path(
                &entry.path(),
                &dest.join(entry.file_name()),
                options,
                ctx,
                current,
            )?;
        }
        let _ = std::fs::set_permissions(dest, meta.permissions());
    } else if file_type.is_symlink() {
        if std::fs::symlink_metadata(dest).is_ok() {
            if !options.overwrite {
                bail!("Destination already exists: {}", dest.display());
            }
            let dest_meta = std::fs::symlink_metadata(dest)?;
            if dest_meta.is_dir() {
                std::fs::remove_dir_all(dest)?;
            } else {
                std::fs::remove_file(dest)?;
            }
        }
        #[cfg(unix)]
        {
            let target = std::fs::read_link(src)?;
            std::os::unix::fs::symlink(target, dest)?;
        }
        #[cfg(not(unix))]
        bail!("Symlink copy is not supported on this platform");
    } else if file_type.is_file() {
        if let Ok(dest_meta) = std::fs::symlink_metadata(dest) {
            if !options.overwrite {
                bail!("Destination already exists: {}", dest.display());
            }
            if dest_meta.is_dir() {
                std::fs::remove_dir_all(dest)?;
            } else {
                std::fs::remove_file(dest)?;
            }
        }
        std::fs::copy(src, dest)?;
    } else {
        bail!("Unsupported file type: {}", src.display());
    }
    *current = current.saturating_add(1);
    ctx.report(*current, 0, format!("Copying {}", src.display()));
    Ok(())
}

#[cfg(unix)]
fn set_local_mode(
    path: &std::path::Path,
    mode: u32,
    recursive: bool,
    ctx: &OperationContext,
    current: &mut u64,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current_path) = stack.pop() {
        ctx.check_cancel()?;
        let meta = std::fs::symlink_metadata(&current_path)?;
        std::fs::set_permissions(
            &current_path,
            std::fs::Permissions::from_mode(mode & 0o7777),
        )?;
        *current = current.saturating_add(1);
        ctx.report(*current, 0, format!("chmod {}", current_path.display()));
        if recursive && meta.file_type().is_dir() {
            for entry in std::fs::read_dir(&current_path)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_uid(value: &str) -> Result<libc::uid_t> {
    if let Ok(uid) = value.trim().parse::<u32>() {
        return Ok(uid);
    }
    use std::ffi::CString;
    let raw = CString::new(value).map_err(|_| anyhow::anyhow!("Invalid owner name"))?;
    let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                raw.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            bail!("Unknown user '{}'", value);
        }
        return Ok(pwd.pw_uid);
    }
}

#[cfg(unix)]
fn resolve_gid(value: &str) -> Result<libc::gid_t> {
    if let Ok(gid) = value.trim().parse::<u32>() {
        return Ok(gid);
    }
    use std::ffi::CString;
    let raw = CString::new(value).map_err(|_| anyhow::anyhow!("Invalid group name"))?;
    let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
    loop {
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrnam_r(
                raw.as_ptr(),
                &mut grp,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 256 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            bail!("Unknown group '{}'", value);
        }
        return Ok(grp.gr_gid);
    }
}

#[cfg(unix)]
fn set_local_owner(
    path: &std::path::Path,
    uid: Option<libc::uid_t>,
    gid: Option<libc::gid_t>,
    recursive: bool,
    ctx: &OperationContext,
    current: &mut u64,
) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current_path) = stack.pop() {
        ctx.check_cancel()?;
        let meta = std::fs::symlink_metadata(&current_path)?;
        let raw = CString::new(current_path.as_os_str().as_bytes())
            .map_err(|_| anyhow::anyhow!("Path contains NUL byte"))?;
        let rc = unsafe { libc::lchown(raw.as_ptr(), uid.unwrap_or(!0), gid.unwrap_or(!0)) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        *current = current.saturating_add(1);
        ctx.report(*current, 0, format!("chown {}", current_path.display()));
        if recursive && meta.file_type().is_dir() {
            for entry in std::fs::read_dir(&current_path)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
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

    #[tokio::test]
    async fn test_local_backend_high_level_operations_and_validation() -> Result<()> {
        let dir = tempdir()?;
        let backend = LocalBackend;
        let src_dir = dir.path().join("src");
        let nested = src_dir.join("nested");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(src_dir.join("a.txt"), b"hello")?;
        std::fs::write(nested.join("b.txt"), b"world")?;
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());

        // mkdir recursive and non-recursive failure for existing path.
        let new_dir = dir.path().join("new").join("child");
        backend.create_dir(&new_dir, true).await?;
        assert!(new_dir.is_dir());
        assert!(backend.create_dir(&new_dir, false).await.is_err());

        // copy directory recursively, reject overwrite unless allowed.
        let copy_dir = dir.path().join("copy");
        backend
            .copy_entry(
                &src_dir,
                &copy_dir,
                &CopyOptions {
                    overwrite: false,
                    recursive: true,
                },
                &ctx,
            )
            .await?;
        assert_eq!(std::fs::read(copy_dir.join("a.txt"))?, b"hello");
        assert_eq!(
            std::fs::read(copy_dir.join("nested").join("b.txt"))?,
            b"world"
        );
        assert!(backend
            .copy_entry(
                &src_dir,
                &copy_dir,
                &CopyOptions {
                    overwrite: false,
                    recursive: true
                },
                &ctx,
            )
            .await
            .is_err());
        backend
            .copy_entry(
                &src_dir,
                &copy_dir,
                &CopyOptions {
                    overwrite: true,
                    recursive: true,
                },
                &ctx,
            )
            .await?;

        // copy into itself/descendant is rejected.
        assert!(backend
            .copy_entry(
                &src_dir,
                &src_dir.join("nested"),
                &CopyOptions {
                    overwrite: true,
                    recursive: true
                },
                &ctx,
            )
            .await
            .is_err());

        // rename and move with overwrite semantics.
        let renamed = dir.path().join("renamed.txt");
        backend
            .rename_entry(&copy_dir.join("a.txt"), &renamed, false)
            .await?;
        assert!(!copy_dir.join("a.txt").exists());
        assert_eq!(std::fs::read(&renamed)?, b"hello");
        assert!(backend
            .rename_entry(&src_dir.join("a.txt"), &renamed, false)
            .await
            .is_err());
        backend
            .rename_entry(&src_dir.join("a.txt"), &renamed, true)
            .await?;
        let moved_dir = dir.path().join("moved");
        backend
            .move_entry(
                &copy_dir,
                &moved_dir,
                &MoveOptions { overwrite: false },
                &ctx,
            )
            .await?;
        assert!(moved_dir.join("nested").join("b.txt").exists());
        assert!(backend
            .move_entry(
                &moved_dir,
                &moved_dir.join("nested").join("inside"),
                &MoveOptions { overwrite: false },
                &ctx,
            )
            .await
            .is_err());

        // delete: non-recursive directory rejects, recursive succeeds.
        assert!(backend.delete_entry(&moved_dir, false, &ctx).await.is_err());
        backend.delete_entry(&moved_dir, true, &ctx).await?;
        assert!(!moved_dir.exists());

        // Progress callback and cancellation.
        let progress_count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let progress_clone = progress_count.clone();
        let progress_ctx = OperationContext::with_progress(
            tokio_util::sync::CancellationToken::new(),
            std::sync::Arc::new(move |current, _total, _message| {
                progress_clone.store(current, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        backend.delete_entry(&renamed, false, &progress_ctx).await?;
        assert_eq!(progress_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        let cancelled = tokio_util::sync::CancellationToken::new();
        cancelled.cancel();
        let cancel_ctx = OperationContext::new(cancelled);
        assert!(backend
            .delete_entry(&src_dir, false, &cancel_ctx)
            .await
            .is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode_file = dir.path().join("mode.txt");
            std::fs::write(&mode_file, b"x")?;
            backend.set_mode(&mode_file, 0o600, false, &ctx).await?;
            let mode = std::fs::metadata(&mode_file)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let uid = unsafe { libc::getuid() };
            let gid = unsafe { libc::getgid() };
            backend
                .set_owner(
                    &mode_file,
                    Some(&uid.to_string()),
                    Some(&gid.to_string()),
                    false,
                    &ctx,
                )
                .await?;
        }
        Ok(())
    }
}
