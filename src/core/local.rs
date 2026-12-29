use super::{
    BackendCapabilities, BackendKind, CopyOptions, FileInfo, FileKind, FileMetadata, MoveOptions,
    OperationContext, StorageBackend, TransferOverwriteTarget, TransferWriteSession,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub struct LocalBackend;

struct LocalTransferWriter {
    file: fs::File,
    /// Set only for exclusively created destinations. On abort these partial
    /// files are removed; overwrite sessions keep the partial result because
    /// the original destination contents are already gone.
    created_path: Option<PathBuf>,
}

#[cfg(unix)]
fn transfer_parent(path: &std::path::Path) -> Result<(std::fs::File, std::ffi::CString)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Component;

    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
    let name = std::ffi::CString::new(
        path.file_name()
            .ok_or_else(|| anyhow::anyhow!("Missing filename"))?
            .as_bytes(),
    )?;
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(if parent.is_absolute() { "/" } else { "." })?;
    for component in parent.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                let name = std::ffi::CString::new(name.as_bytes())?;
                // Parent directories may be symlinks (for example /home or
                // /tmp on some systems). The final path component is still
                // opened with O_NOFOLLOW by each operation; overwrite also
                // verifies the resolved parent identity.
                let fd = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                dir = unsafe { std::fs::File::from_raw_fd(fd) };
            }
            _ => anyhow::bail!("Unsupported transfer path"),
        }
    }
    Ok((dir, name))
}

#[cfg(unix)]
struct LocalOverwrite {
    path: PathBuf,
    parent_identity: (u64, u64),
    snapshot: LocalFileSnapshot,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct LocalFileSnapshot {
    dev: u64,
    ino: u64,
    size: u64,
    ctime: i64,
    ctime_nsec: i64,
    mode: u32,
    nlink: u64,
}

#[cfg(unix)]
impl LocalFileSnapshot {
    fn new(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            mode: metadata.mode(),
            nlink: metadata.nlink(),
        }
    }
}

#[cfg(unix)]
#[async_trait]
impl TransferOverwriteTarget for LocalOverwrite {
    async fn begin(self: Box<Self>) -> Result<Box<dyn TransferWriteSession>> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::MetadataExt;
        let (current_parent, name) = transfer_parent(&self.path)?;
        let actual_parent = current_parent.metadata()?;
        anyhow::ensure!(
            self.parent_identity == (actual_parent.dev(), actual_parent.ino()),
            "Destination parent changed before overwrite"
        );
        let fd = unsafe {
            libc::openat(
                current_parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.is_file() && LocalFileSnapshot::new(&metadata) == self.snapshot,
            "Destination changed before overwrite"
        );
        let mut current = std::mem::MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe {
            libc::fstatat(
                current_parent.as_raw_fd(),
                name.as_ptr(),
                current.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let current = unsafe { current.assume_init() };
        anyhow::ensure!(
            current.st_mode & libc::S_IFMT == libc::S_IFREG
                && current.st_dev as u64 == metadata.dev()
                && current.st_ino as u64 == metadata.ino(),
            "Destination changed before overwrite"
        );
        file.set_len(0)?;
        Ok(Box::new(LocalTransferWriter {
            file: fs::File::from_std(file),
            created_path: None,
        }))
    }
}

#[async_trait]
impl TransferWriteSession for LocalTransferWriter {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data).await?;
        // tokio::fs::File buffers writes in a blocking task; flush waits for
        // completion so progress and errors reflect actual disk writes.
        self.file.flush().await?;
        Ok(())
    }

    #[cfg(unix)]
    async fn set_mode(&mut self, mode: u32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        self.file
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))
            .await?;
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.file.flush().await?;
        self.created_path = None;
        Ok(())
    }

    async fn abort(&mut self) {
        let _ = self.file.flush().await;
        if let Some(path) = self.created_path.take() {
            let _ = fs::remove_file(path).await;
        }
    }
}

#[async_trait]
impl StorageBackend for LocalBackend {
    fn storage_uri(&self, path: &std::path::Path) -> Result<String> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        reqwest::Url::from_file_path(absolute)
            .map(|url| url.to_string())
            .map_err(|_| anyhow::anyhow!("Cannot represent local path as a URI"))
    }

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
            match self.get_metadata(&entry.path()).await {
                Ok(metadata) => entries.push(metadata),
                Err(error) => log::warn!("Skipping entry {:?}: {}", entry.path(), error),
            }
        }

        Ok(entries)
    }

    async fn list_transfer_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
        let mut entries = Vec::new();
        let mut read_dir = fs::read_dir(path).await?;
        while let Some(entry) = read_dir.next_entry().await? {
            entries.push(self.get_metadata(&entry.path()).await?);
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

    async fn canonical_hash_cancellable(
        &self,
        path: &PathBuf,
        cancel: CancellationToken,
    ) -> Result<crate::core::ContentHash> {
        Ok(crate::core::ContentHash::blake3(
            self.hash_file_cancellable(path, cancel).await?,
        ))
    }

    async fn file_identity(&self, path: &PathBuf) -> Result<Option<crate::core::FileIdentity>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path = path.clone();
            let identity = tokio::task::spawn_blocking(move || {
                std::fs::symlink_metadata(&path).map(|meta| crate::core::FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                })
            })
            .await??;
            Ok(Some(identity))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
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

    async fn transfer_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
        let metadata = fs::symlink_metadata(path).await?;
        anyhow::ensure!(
            metadata.is_file() || metadata.is_dir() || metadata.file_type().is_symlink(),
            "Unsupported local file type: {}",
            path.display()
        );
        self.get_metadata(path).await
    }

    async fn transfer_source_identity(
        &self,
        path: &PathBuf,
    ) -> Result<Option<super::TransferSourceIdentity>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::symlink_metadata(path).await?;
            Ok(Some(super::TransferSourceIdentity(format!(
                "{}:{}",
                metadata.dev(),
                metadata.ino()
            ))))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
    }

    async fn read_transfer_range(
        &self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            anyhow::bail!("Operation cancelled");
        }
        use tokio::io::AsyncSeekExt;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let mut file = options.open(path).await?;
        anyhow::ensure!(file.metadata().await?.is_file(), "Not a regular file");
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

    fn supports_transfer_write(&self) -> bool {
        true
    }

    async fn begin_transfer_write(&self, path: &PathBuf) -> Result<Box<dyn TransferWriteSession>> {
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd};
            let (parent, name) = transfer_parent(path)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o666,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            return Ok(Box::new(LocalTransferWriter {
                file: fs::File::from_std(unsafe { std::fs::File::from_raw_fd(fd) }),
                created_path: Some(path.clone()),
            }));
        }
        #[cfg(not(unix))]
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .await?;
            Ok(Box::new(LocalTransferWriter {
                file,
                created_path: Some(path.clone()),
            }))
        }
    }

    #[cfg(unix)]
    async fn prepare_transfer_overwrite(
        &self,
        path: &PathBuf,
    ) -> Result<Option<Box<dyn TransferOverwriteTarget>>> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::MetadataExt;
        let (parent, name) = transfer_parent(path)?;
        let parent_metadata = parent.metadata()?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Ok(None);
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Ok(None);
        }
        Ok(Some(Box::new(LocalOverwrite {
            path: path.clone(),
            parent_identity: (parent_metadata.dev(), parent_metadata.ino()),
            snapshot: LocalFileSnapshot::new(&metadata),
        })))
    }

    #[cfg(unix)]
    async fn create_transfer_directory(&self, path: &PathBuf) -> Result<()> {
        use std::os::fd::AsRawFd;
        let (parent, name) = transfer_parent(path)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn transfer_mode(&self, path: &PathBuf) -> Result<u32> {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::symlink_metadata(path).await?.permissions().mode() & 0o7777)
    }

    #[cfg(unix)]
    async fn set_transfer_directory_mode(&self, path: &PathBuf, mode: u32) -> Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::PermissionsExt;
        let (parent, name) = transfer_parent(path)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let dir = unsafe { std::fs::File::from_raw_fd(fd) };
        dir.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
        Ok(())
    }

    #[cfg(unix)]
    async fn read_transfer_symlink(&self, path: &PathBuf) -> Result<PathBuf> {
        Ok(fs::read_link(path).await?)
    }

    #[cfg(unix)]
    async fn create_transfer_symlink(&self, path: &PathBuf, target: &PathBuf) -> Result<()> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let (parent, name) = transfer_parent(path)?;
        let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
        if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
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
        // rename(2) replaces a regular file or empty directory atomically on
        // Unix. A non-empty directory target fails without removing the old
        // destination; callers can surface that error instead of losing data.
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
        if !options.recursive && self.transfer_metadata(src).await?.is_dir {
            bail!("Directory copy requires recursive mode: {}", src.display());
        }
        super::transfer::transfer_exact(
            std::sync::Arc::new(LocalBackend),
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
            std::sync::Arc::new(LocalBackend),
            src.clone(),
            dest.clone(),
            true,
            options.overwrite,
            ctx.clone(),
        )
        .await
    }

    async fn try_atomic_move_no_replace(
        &self,
        src: &PathBuf,
        dest: &PathBuf,
        ctx: &OperationContext,
    ) -> Result<bool> {
        ctx.check_cancel()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;

            fn fallback(error: &std::io::Error) -> bool {
                matches!(
                    error.raw_os_error(),
                    Some(
                        libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::ELOOP
                    )
                )
            }
            let (src_parent, src) = match transfer_parent(src) {
                Ok(value) => value,
                Err(error) => {
                    if error.downcast_ref::<std::io::Error>().is_some_and(fallback) {
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            let (dest_parent, dest) = match transfer_parent(dest) {
                Ok(value) => value,
                Err(error) => {
                    if error.downcast_ref::<std::io::Error>().is_some_and(fallback) {
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            let result = tokio::task::spawn_blocking(move || {
                // Both C strings remain alive until the syscall returns.
                let result = unsafe {
                    libc::renameat2(
                        src_parent.as_raw_fd(),
                        src.as_ptr(),
                        dest_parent.as_raw_fd(),
                        dest.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if result == 0 {
                    return Ok(true);
                }
                let error = std::io::Error::last_os_error();
                if fallback(&error) {
                    return Ok(false);
                }
                Err(error)
            })
            .await??;
            Ok(result)
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;

            fn fallback(error: &std::io::Error) -> bool {
                matches!(
                    error.raw_os_error(),
                    Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::ENOTSUP | libc::ELOOP)
                )
            }
            let (src_parent, src) = match transfer_parent(src) {
                Ok(value) => value,
                Err(error) => {
                    if error.downcast_ref::<std::io::Error>().is_some_and(fallback) {
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            let (dest_parent, dest) = match transfer_parent(dest) {
                Ok(value) => value,
                Err(error) => {
                    if error.downcast_ref::<std::io::Error>().is_some_and(fallback) {
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            let result = tokio::task::spawn_blocking(move || {
                // Both C strings remain alive until the syscall returns.
                let result = unsafe {
                    libc::renameatx_np(
                        src_parent.as_raw_fd(),
                        src.as_ptr(),
                        dest_parent.as_raw_fd(),
                        dest.as_ptr(),
                        libc::RENAME_EXCL,
                    )
                };
                if result == 0 {
                    return Ok(true);
                }
                let error = std::io::Error::last_os_error();
                if fallback(&error) {
                    return Ok(false);
                }
                Err(error)
            })
            .await??;
            Ok(result)
        }
        // WORKAROUND(#42): Android and other platforms fall back to non-atomic move handling.
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (src, dest);
            Ok(false)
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
    let meta = std::fs::symlink_metadata(path)?;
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
    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_operations_follow_symlinked_parent_directories() -> Result<()> {
        use super::{LocalBackend, StorageBackend};
        let dir = tempdir()?;
        let real = dir.path().join("real");
        std::fs::create_dir(&real)?;
        let link = dir.path().join("linked");
        std::os::unix::fs::symlink(&real, &link)?;
        let backend = LocalBackend;
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());

        let file = link.join("created.txt");
        let mut writer = backend.begin_transfer_write(&file).await?;
        writer.write_chunk(b"payload").await?;
        writer.finish().await?;
        assert_eq!(std::fs::read(real.join("created.txt"))?, b"payload");
        assert!(backend.begin_transfer_write(&file).await.is_err());

        backend.create_transfer_directory(&link.join("sub")).await?;
        assert!(real.join("sub").is_dir());

        let src = dir.path().join("move-src.txt");
        std::fs::write(&src, b"move")?;
        let dest = link.join("moved.txt");
        assert!(
            backend
                .try_atomic_move_no_replace(&src, &dest, &ctx)
                .await?
                || {
                    backend
                        .move_entry(&src, &dest, &MoveOptions { overwrite: false }, &ctx)
                        .await?;
                    true
                }
        );
        assert_eq!(std::fs::read(real.join("moved.txt"))?, b"move");
        assert!(!src.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_writer_abort_removes_only_exclusive_partial_files() -> Result<()> {
        use super::{LocalBackend, StorageBackend};
        let dir = tempdir()?;
        let backend = LocalBackend;

        let created = dir.path().join("created.txt");
        let mut writer = backend.begin_transfer_write(&created).await?;
        writer.write_chunk(b"partial").await?;
        writer.abort().await;
        assert!(!created.exists());

        let overwritten = dir.path().join("overwritten.txt");
        std::fs::write(&overwritten, b"original")?;
        let target = backend
            .prepare_transfer_overwrite(&overwritten)
            .await?
            .expect("overwrite target");
        let mut writer = target.begin().await?;
        writer.write_chunk(b"partial").await?;
        writer.abort().await;
        assert_eq!(std::fs::read(&overwritten)?, b"partial");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn overwrite_rechecks_parent_and_destination_identity() -> Result<()> {
        use super::{LocalBackend, StorageBackend};
        let dir = tempdir()?;
        let backend = LocalBackend;
        let real_a = dir.path().join("a");
        let real_b = dir.path().join("b");
        std::fs::create_dir(&real_a)?;
        std::fs::create_dir(&real_b)?;
        std::fs::write(real_a.join("file"), b"a")?;
        std::fs::write(real_b.join("file"), b"b")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real_a, &link)?;

        let target = backend
            .prepare_transfer_overwrite(&link.join("file"))
            .await?
            .expect("overwrite target");
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&real_b, &link)?;
        let error = target.begin().await.err().unwrap().to_string();
        assert!(error.contains("parent changed"), "{error}");
        assert_eq!(std::fs::read(real_a.join("file"))?, b"a");
        assert_eq!(std::fs::read(real_b.join("file"))?, b"b");

        let target = backend
            .prepare_transfer_overwrite(&link.join("file"))
            .await?
            .expect("overwrite target");
        std::fs::remove_file(real_b.join("file"))?;
        std::os::unix::fs::symlink(real_a.join("file"), real_b.join("file"))?;
        let error = target.begin().await.err().unwrap().to_string();
        assert!(
            error.contains("Destination changed") || error.contains("Too many"),
            "{error}"
        );
        assert_eq!(std::fs::read(real_a.join("file"))?, b"a");
        std::fs::remove_file(real_b.join("file"))?;
        std::fs::write(real_b.join("file"), b"b")?;

        let target = backend
            .prepare_transfer_overwrite(&link.join("file"))
            .await?
            .expect("overwrite target");
        std::fs::write(real_b.join("file"), b"changed")?;
        let error = target.begin().await.err().unwrap().to_string();
        assert!(error.contains("Destination changed"), "{error}");
        assert_eq!(std::fs::read(real_b.join("file"))?, b"changed");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn atomic_move_rejects_existing_destination_and_falls_back_on_loop() -> Result<()> {
        use super::{LocalBackend, StorageBackend};
        let dir = tempdir()?;
        let backend = LocalBackend;
        let ctx = OperationContext::new(tokio_util::sync::CancellationToken::new());
        let real = dir.path().join("real");
        std::fs::create_dir(&real)?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        let src = dir.path().join("src");
        std::fs::write(&src, b"one")?;
        let dest = link.join("dest");
        assert!(
            backend
                .try_atomic_move_no_replace(&src, &dest, &ctx)
                .await?
        );
        assert_eq!(std::fs::read(real.join("dest"))?, b"one");

        let src2 = dir.path().join("src2");
        std::fs::write(&src2, b"two")?;
        assert!(backend
            .try_atomic_move_no_replace(&src2, &dest, &ctx)
            .await
            .is_err());
        assert_eq!(std::fs::read(&src2)?, b"two");
        assert_eq!(std::fs::read(real.join("dest"))?, b"one");

        let loop_link = dir.path().join("loop");
        std::os::unix::fs::symlink(&loop_link, &loop_link)?;
        let loop_dest = loop_link.join("dest");
        assert!(
            !backend
                .try_atomic_move_no_replace(&src2, &loop_dest, &ctx)
                .await?
        );
        assert_eq!(std::fs::read(&src2)?, b"two");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_rejects_special_files() {
        use super::{LocalBackend, StorageBackend};
        assert!(LocalBackend
            .transfer_metadata(&"/dev/null".into())
            .await
            .is_err());
    }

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

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_source_identity_changes_when_file_is_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let backend = LocalBackend;
        let path = dir.path().join("source.txt");
        std::fs::write(&path, b"old!")?;
        let first = backend
            .transfer_source_identity(&path)
            .await?
            .expect("local identity");
        let same = backend
            .transfer_source_identity(&path)
            .await?
            .expect("local identity");
        assert_eq!(first, same);

        let replacement = dir.path().join("replacement.txt");
        std::fs::write(&replacement, b"new!")?;
        std::fs::rename(&replacement, &path)?;
        let after = backend
            .transfer_source_identity(&path)
            .await?
            .expect("local identity");
        assert_ne!(first, after);
        Ok(())
    }

    #[tokio::test]
    async fn rename_entry_overwrite_failure_preserves_existing_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let backend = LocalBackend;
        let source = dir.path().join("source.txt");
        let destination = dir.path().join("destination");
        std::fs::write(&source, b"new")?;
        std::fs::create_dir(&destination)?;
        std::fs::write(destination.join("keep.txt"), b"old")?;

        assert!(backend
            .rename_entry(&source, &destination, true)
            .await
            .is_err());
        assert_eq!(std::fs::read(&source)?, b"new");
        assert_eq!(std::fs::read(destination.join("keep.txt"))?, b"old");
        Ok(())
    }
}
