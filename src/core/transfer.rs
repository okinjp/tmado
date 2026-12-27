use super::{
    BackendKind, OperationContext, StorageBackend, TransferOverwriteTarget, TransferSourceIdentity,
    TransferWriteSession,
};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Component, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const CHUNK_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub struct TransferConflict {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub destination_kind: BackendKind,
    pub can_overwrite: bool,
    pub source_is_directory: bool,
    pub destination_is_symlink: bool,
    pub destination_is_directory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictDecision {
    Overwrite,
    SaveAs(PathBuf),
    Skip,
}

#[derive(Clone, Debug)]
pub struct TransferConflictPrompt {
    pub conflicts: Vec<TransferConflict>,
    /// Decisions from a previous round, aligned with `conflicts`.
    pub previous: Option<Vec<ConflictDecision>>,
    pub message: Option<String>,
}

fn basename_bytes(name: &OsStr) -> Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(name.as_bytes())
    }
    #[cfg(not(unix))]
    {
        Cow::Owned(name.to_string_lossy().into_owned().into_bytes())
    }
}

/// Validate a single filename component for the destination backend. This is
/// shared by the conflict UI and core revalidation so both enforce the same
/// backend-specific syntax rules.
pub fn validate_transfer_basename(kind: BackendKind, name: &OsStr) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("Enter a non-empty filename");
    }
    let bytes = basename_bytes(name);
    if bytes.as_ref() == b"." || bytes.as_ref() == b".." {
        return Err("Enter a non-empty filename other than . or ..");
    }
    if bytes.contains(&0) {
        return Err("Filename cannot contain NUL");
    }
    match kind {
        BackendKind::Local => {
            if bytes.contains(&b'/') {
                return Err("Filename cannot contain '/'");
            }
            Ok(())
        }
        BackendKind::Ssh => {
            // SFTP paths are byte strings on Unix; only '/' and NUL are
            // forbidden in a single component.
            if bytes.contains(&b'/') {
                return Err("SSH filename cannot contain '/'");
            }
            Ok(())
        }
        BackendKind::OneDrive => {
            let text = name
                .to_str()
                .ok_or("OneDrive filename must be valid UTF-8")?;
            if text.chars().any(|c| c.is_control())
                || text
                    .chars()
                    .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            {
                return Err(
                    "OneDrive filename cannot contain control characters or any of / \\ : * ? \" < > |",
                );
            }
            if text.ends_with(' ') || text.ends_with('.') {
                return Err("OneDrive filename cannot end with a space or period");
            }
            Ok(())
        }
        BackendKind::Rclone => {
            // rclone addresses remotes with '/' separators and passes names as
            // OS arguments, so other bytes are left to the remote driver.
            if bytes.contains(&b'/') {
                return Err("rclone filename cannot contain '/'");
            }
            Ok(())
        }
    }
}

#[derive(Clone, Debug)]
pub struct TransferReport {
    pub completed_sources: Vec<PathBuf>,
    pub skipped_sources: Vec<PathBuf>,
}

pub type ConflictResolver = Arc<
    dyn Fn(
            TransferConflictPrompt,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<ConflictDecision>>> + Send>>
        + Send
        + Sync,
>;

enum TransferReader {
    Session(Box<dyn super::TransferSession>),
    Backend(Arc<dyn StorageBackend>),
}

impl TransferReader {
    async fn read_range(
        &mut self,
        path: &PathBuf,
        offset: u64,
        length: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        match self {
            TransferReader::Session(session) => {
                session.read_range(path, offset, length, cancel).await
            }
            TransferReader::Backend(backend) => {
                tokio::select! {
                    result = backend.read_transfer_range(path, offset, length, cancel) => result,
                    _ = cancel.cancelled() => anyhow::bail!("Operation cancelled"),
                }
            }
        }
    }

    async fn close(&mut self) {
        if let TransferReader::Session(session) = self {
            session.close().await;
        }
    }
}

enum TransferWriterFactory {
    Session(Box<dyn super::TransferSession>),
    Backend(Arc<dyn StorageBackend>),
}

impl TransferWriterFactory {
    async fn begin_write(
        &mut self,
        path: &PathBuf,
        size: u64,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn TransferWriteSession>> {
        match self {
            TransferWriterFactory::Session(session) => {
                session.begin_write(path, size, cancel).await
            }
            TransferWriterFactory::Backend(backend) => {
                tokio::select! {
                    result = backend.begin_transfer_write_sized(path, size) => result,
                    _ = cancel.cancelled() => anyhow::bail!("Operation cancelled"),
                }
            }
        }
    }

    async fn close(&mut self) {
        if let TransferWriterFactory::Session(session) = self {
            session.close().await;
        }
    }
}

struct Item {
    source: PathBuf,
    destination: PathBuf,
    directory: bool,
    size: u64,
    modified: Option<chrono::DateTime<chrono::Utc>>,
    source_identity: Option<TransferSourceIdentity>,
    parent: Option<usize>,
    merge: bool,
    conflict: Option<usize>,
    overwrite: Option<Box<dyn TransferOverwriteTarget>>,
    skipped: bool,
}

async fn ensure_source_identity(
    source: &dyn StorageBackend,
    item: &Item,
    context: &str,
) -> Result<()> {
    let current = source.transfer_source_identity(&item.source).await?;
    anyhow::ensure!(
        current == item.source_identity,
        "{}: source identity changed: {}",
        context,
        item.source.display()
    );
    Ok(())
}

/// Copy a batch before deleting any source. Destinations require exclusive
/// creation; backends without it must not fall back to overwriting writes.
pub async fn transfer(
    source: Arc<dyn StorageBackend>,
    destination: Arc<dyn StorageBackend>,
    sources: Vec<PathBuf>,
    destination_dir: PathBuf,
    move_items: bool,
    ctx: OperationContext,
) -> Result<()> {
    transfer_with_resolver(
        source,
        destination,
        sources,
        destination_dir,
        move_items,
        ctx,
        None,
    )
    .await
    .map(|_| ())
}

pub async fn transfer_with_resolver(
    source: Arc<dyn StorageBackend>,
    destination: Arc<dyn StorageBackend>,
    sources: Vec<PathBuf>,
    destination_dir: PathBuf,
    move_items: bool,
    ctx: OperationContext,
    resolver: Option<ConflictResolver>,
) -> Result<TransferReport> {
    transfer_impl(
        source,
        destination,
        sources,
        destination_dir,
        move_items,
        ctx,
        resolver,
        false,
        true,
    )
    .await
}

pub(crate) async fn transfer_exact(
    backend: Arc<dyn StorageBackend>,
    source: PathBuf,
    destination: PathBuf,
    move_items: bool,
    overwrite: bool,
    ctx: OperationContext,
) -> Result<()> {
    let resolver: Option<ConflictResolver> = if overwrite {
        Some(Arc::new(|prompt| {
            Box::pin(async move {
                Ok(prompt
                    .conflicts
                    .into_iter()
                    .map(|_| ConflictDecision::Overwrite)
                    .collect())
            })
        }))
    } else {
        None
    };
    transfer_impl(
        backend.clone(),
        backend,
        vec![source],
        destination,
        move_items,
        ctx,
        resolver,
        true,
        overwrite,
    )
    .await
    .map(|_| ())
}

async fn transfer_impl(
    source: Arc<dyn StorageBackend>,
    destination: Arc<dyn StorageBackend>,
    sources: Vec<PathBuf>,
    destination_dir: PathBuf,
    move_items: bool,
    ctx: OperationContext,
    resolver: Option<ConflictResolver>,
    exact_destination: bool,
    merge_existing: bool,
) -> Result<TransferReport> {
    anyhow::ensure!(!sources.is_empty(), "No source items selected");
    anyhow::ensure!(
        !destination_dir
            .components()
            .any(|part| part == Component::ParentDir)
            && sources
                .iter()
                .all(|path| !path.components().any(|part| part == Component::ParentDir)),
        "Transfer paths containing '..' are not supported"
    );
    anyhow::ensure!(
        destination.supports_transfer_write(),
        "Destination backend does not support safe exclusive file creation"
    );
    let (parent, explicit_name) = if exact_destination {
        let parent = destination_dir
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .context("Destination must have an existing parent directory")?
            .to_path_buf();
        let name = destination_dir
            .file_name()
            .context("Destination has no file name")?
            .to_os_string();
        let metadata = destination.get_metadata(&parent).await?;
        anyhow::ensure!(
            metadata.is_dir && !metadata.is_symlink,
            "Destination parent must be a directory: {}",
            parent.display()
        );
        (parent, Some(name))
    } else {
        match destination.get_metadata(&destination_dir).await {
            Ok(meta) if meta.is_dir && !meta.is_symlink => (destination_dir.clone(), None),
            other => {
                anyhow::ensure!(
                    sources.len() == 1,
                    "Destination must be an existing directory for multiple items: {}",
                    destination_dir.display()
                );
                let parent = destination_dir
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .context("Destination must have an existing parent directory")?
                    .to_path_buf();
                let name = destination_dir
                    .file_name()
                    .context("Destination has no file name")?
                    .to_os_string();
                let meta = destination.get_metadata(&parent).await.with_context(|| {
                    format!(
                        "Cannot resolve destination {}: {other:?}",
                        destination_dir.display()
                    )
                })?;
                anyhow::ensure!(
                    meta.is_dir && !meta.is_symlink,
                    "Destination parent must be a directory: {}",
                    parent.display()
                );
                (parent, Some(name))
            }
        }
    };
    let mut names = HashSet::new();
    let mut stack = Vec::new();
    let same_namespace = Arc::ptr_eq(&source, &destination)
        || (source.kind() == BackendKind::Local && destination.kind() == BackendKind::Local)
        || (source.kind() == BackendKind::Ssh
            && destination.kind() == BackendKind::Ssh
            && source.scope_id() == destination.scope_id());
    let mut local_sources = Vec::new();
    if source.kind() == BackendKind::Local && destination.kind() == BackendKind::Local {
        for src in &sources {
            local_sources.push(tokio::fs::canonicalize(src).await?);
        }
    }
    for (index, src) in sources.iter().enumerate() {
        ctx.check_cancel()?;
        anyhow::ensure!(
            !sources
                .iter()
                .enumerate()
                .any(|(i, other)| i != index && src.starts_with(other)),
            "Source selections overlap: {}",
            src.display()
        );
        let name = explicit_name
            .as_deref()
            .or_else(|| src.file_name())
            .context("Source has no file name")?;
        anyhow::ensure!(names.insert(name.to_os_string()), "Source names collide");
        stack.push((src.clone(), parent.join(name), None, false));
        if source.kind() == BackendKind::Local && destination.kind() == BackendKind::Local {
            let canonical_src = tokio::fs::canonicalize(src).await?;
            let canonical_dest = tokio::fs::canonicalize(&parent).await?;
            anyhow::ensure!(
                !canonical_dest.starts_with(&canonical_src),
                "Cannot copy into the source or its descendant"
            );
        } else if Arc::ptr_eq(&source, &destination)
            || (source.kind() == BackendKind::Ssh
                && destination.kind() == BackendKind::Ssh
                && source.scope_id() == destination.scope_id())
        {
            anyhow::ensure!(
                !parent.starts_with(src),
                "Cannot copy into the source or its descendant"
            );
        }
    }

    let mut items = Vec::new();
    let mut conflicts = Vec::new();
    let mut listings = HashMap::new();
    while let Some((src, dst, parent_index, parent_is_new)) = stack.pop() {
        ctx.check_cancel()?;
        let meta = source.transfer_metadata(&src).await?;
        let source_identity = source.transfer_source_identity(&src).await?;
        anyhow::ensure!(
            !meta.is_symlink,
            "Symlink is not supported: {}",
            src.display()
        );
        let existing = if parent_is_new {
            None
        } else {
            let parent = dst
                .parent()
                .context("Destination has no parent")?
                .to_path_buf();
            if !listings.contains_key(&parent) {
                listings.insert(
                    parent.clone(),
                    destination.list_transfer_directory(&parent).await?,
                );
            }
            listings[&parent]
                .iter()
                .find(|entry| entry.path.file_name() == dst.file_name())
                .cloned()
        };
        let merge = meta.is_dir
            && existing
                .as_ref()
                .is_some_and(|entry| entry.is_dir && !entry.is_symlink);
        anyhow::ensure!(
            !merge || merge_existing,
            "Destination already exists: {}",
            dst.display()
        );
        if merge && same_namespace {
            let same = if source.kind() == BackendKind::Local
                && destination.kind() == BackendKind::Local
            {
                tokio::fs::canonicalize(&src).await? == tokio::fs::canonicalize(&dst).await?
            } else {
                src == dst
            };
            anyhow::ensure!(
                !same,
                "Cannot merge a directory into itself: {}",
                src.display()
            );
        }
        let mut overwrite = None;
        let conflict = if let Some(existing) = existing.filter(|_| !merge) {
            let source_target = if !local_sources.is_empty() && !existing.is_symlink {
                let canonical = tokio::fs::canonicalize(&dst).await?;
                local_sources.iter().any(|path| canonical.starts_with(path))
            } else {
                same_namespace && sources.iter().any(|path| dst.starts_with(path))
            };
            if !meta.is_dir && !existing.is_dir && !existing.is_symlink && !source_target {
                overwrite = destination.prepare_transfer_overwrite(&dst).await?;
            }
            let index = conflicts.len();
            conflicts.push(TransferConflict {
                source: src.clone(),
                destination: dst.clone(),
                destination_kind: destination.kind(),
                can_overwrite: overwrite.is_some(),
                source_is_directory: meta.is_dir,
                destination_is_symlink: existing.is_symlink,
                destination_is_directory: existing.is_dir && !existing.is_symlink,
            });
            Some(index)
        } else {
            None
        };
        let index = items.len();
        if meta.is_dir {
            for entry in source.list_transfer_directory(&src).await? {
                anyhow::ensure!(
                    entry.path.parent() == Some(src.as_path()),
                    "Invalid directory entry: {}",
                    entry.path.display()
                );
                let name = entry.path.file_name().context("Entry has no file name")?;
                stack.push((entry.path.clone(), dst.join(name), Some(index), !merge));
            }
        }
        items.push(Item {
            source: src,
            destination: dst,
            directory: meta.is_dir,
            size: meta.size,
            modified: meta.modified,
            source_identity,
            parent: parent_index,
            merge,
            conflict,
            overwrite,
            skipped: false,
        });
    }

    let mut previous_decisions: Option<Vec<ConflictDecision>> = None;
    let mut prompt_message: Option<String> = None;
    let mut attempts = 0usize;
    loop {
        let decisions = if conflicts.is_empty() {
            Vec::new()
        } else {
            let resolver = resolver.as_ref().context("Destination already exists")?;
            attempts += 1;
            anyhow::ensure!(
                attempts <= 32,
                "{}",
                prompt_message
                    .take()
                    .unwrap_or_else(|| "Too many conflict resolution attempts".to_string())
            );
            let prompt = TransferConflictPrompt {
                conflicts: conflicts.clone(),
                previous: previous_decisions.clone(),
                message: prompt_message.clone(),
            };
            let decisions = tokio::select! {
                result = resolver(prompt) => result?,
                _ = ctx.cancel.cancelled() => anyhow::bail!("Operation cancelled"),
            };
            anyhow::ensure!(
                decisions.len() == conflicts.len(),
                "Invalid conflict decision count"
            );
            decisions
        };
        ctx.check_cancel()?;
        let mut final_destinations: Vec<PathBuf> = Vec::with_capacity(items.len());
        let mut final_skipped: Vec<bool> = Vec::with_capacity(items.len());
        let mut save_as_items = vec![false; items.len()];
        let mut assigned = HashSet::new();
        let mut failure_message: Option<String> = None;
        for index in 0..items.len() {
            let mut destination_path = if let Some(parent_index) = items[index].parent {
                let name = items[index]
                    .destination
                    .file_name()
                    .context("Missing destination name")?;
                final_destinations[parent_index].join(name)
            } else {
                items[index].destination.clone()
            };
            let mut skipped = items[index]
                .parent
                .is_some_and(|parent| final_skipped[parent]);
            if let Some(conflict_index) = items[index].conflict {
                match &decisions[conflict_index] {
                    ConflictDecision::Skip => skipped = true,
                    ConflictDecision::Overwrite => anyhow::ensure!(
                        items[index].overwrite.is_some(),
                        "Overwrite is not safe for {}",
                        destination_path.display()
                    ),
                    ConflictDecision::SaveAs(path) => {
                        anyhow::ensure!(
                            path.parent() == destination_path.parent()
                                && path.file_name().is_some()
                                && !path.components().any(|part| part == Component::ParentDir),
                            "Save-as destination must have the same parent"
                        );
                        let name = path.file_name().context("Missing save-as filename")?;
                        if let Err(message) = validate_transfer_basename(destination.kind(), name) {
                            failure_message.get_or_insert_with(|| {
                                format!("Invalid save-as filename: {message}")
                            });
                        }
                        let parent = path
                            .parent()
                            .context("Missing save-as parent")?
                            .to_path_buf();
                        let exists = destination
                            .list_transfer_directory(&parent)
                            .await?
                            .iter()
                            .any(|entry| entry.path.file_name() == path.file_name());
                        if exists {
                            failure_message.get_or_insert_with(|| {
                                format!("Save-as destination already exists: {}", path.display())
                            });
                        }
                        destination_path = path.clone();
                        save_as_items[index] = true;
                    }
                }
            }
            if !skipped && !assigned.insert(destination_path.clone()) {
                failure_message.get_or_insert_with(|| {
                    format!(
                        "Transfer destinations collide: {}",
                        destination_path.display()
                    )
                });
            }
            final_destinations.push(destination_path);
            final_skipped.push(skipped);
        }
        if let Some(message) = failure_message {
            anyhow::ensure!(
                previous_decisions.as_ref() != Some(&decisions),
                "{}",
                message
            );
            previous_decisions = Some(decisions);
            prompt_message = Some(message);
            continue;
        }
        for index in 0..items.len() {
            items[index].destination = final_destinations[index].clone();
            items[index].skipped = final_skipped[index];
            if save_as_items[index] {
                items[index].overwrite = None;
            }
        }
        break;
    }

    let mut protected: Vec<bool> = items.iter().map(|item| item.skipped).collect();
    for index in (0..items.len()).rev() {
        if protected[index] {
            if let Some(parent) = items[index].parent {
                protected[parent] = true;
            }
        }
    }

    let same_backend = Arc::ptr_eq(&source, &destination)
        || (source.kind() == BackendKind::Local && destination.kind() == BackendKind::Local);
    if move_items
        && sources.len() == 1
        && same_backend
        && conflicts.is_empty()
        && items.iter().all(|item| !item.merge)
    {
        for item in &items {
            ctx.check_cancel()?;
            let current = source.transfer_metadata(&item.source).await?;
            anyhow::ensure!(
                !current.is_symlink
                    && current.is_dir == item.directory
                    && current.size == item.size
                    && current.modified == item.modified,
                "Source changed before moving: {}",
                item.source.display()
            );
            ensure_source_identity(source.as_ref(), item, "Source changed before moving").await?;
        }
        let target = &items[0].destination;
        if source
            .try_atomic_move_no_replace(&sources[0], target, &ctx)
            .await?
        {
            ctx.report(1, 1, format!("Moved {}", sources[0].display()));
            return Ok(TransferReport {
                completed_sources: sources,
                skipped_sources: Vec::new(),
            });
        }
    }

    let mut source_reader = match source.begin_transfer_session() {
        Some(session) => TransferReader::Session(session),
        None => TransferReader::Backend(Arc::clone(&source)),
    };
    let mut destination_writer = match destination.begin_transfer_session() {
        Some(session) => TransferWriterFactory::Session(session),
        None => TransferWriterFactory::Backend(Arc::clone(&destination)),
    };
    let total = items.len() as u64;
    for (index, item) in items.iter_mut().enumerate() {
        ctx.check_cancel()?;
        if item.skipped {
            continue;
        }
        let result = async {
            let meta = source.transfer_metadata(&item.source).await?;
            anyhow::ensure!(
                !meta.is_symlink
                    && meta.is_dir == item.directory
                    && meta.size == item.size
                    && meta.modified == item.modified,
                "Source changed: {}",
                item.source.display()
            );
            ensure_source_identity(source.as_ref(), item, "Source changed").await?;
            if item.directory {
                if !item.merge {
                    destination
                        .create_transfer_directory(&item.destination)
                        .await?;
                } else {
                    let meta = destination.get_metadata(&item.destination).await?;
                    anyhow::ensure!(
                        meta.is_dir && !meta.is_symlink,
                        "Destination directory changed"
                    );
                }
            } else {
                let mut writer = if let Some(target) = item.overwrite.take() {
                    tokio::select! {
                        result = target.begin_sized(item.size) => result?,
                        _ = ctx.cancel.cancelled() => anyhow::bail!("Operation cancelled"),
                    }
                } else {
                    destination_writer
                        .begin_write(&item.destination, item.size, &ctx.cancel)
                        .await?
                };
                let result = async {
                    let mut offset = 0u64;
                    while offset < item.size {
                        ctx.check_cancel()?;
                        let length = CHUNK_BYTES.min(item.size - offset);
                        let chunk = source_reader
                            .read_range(&item.source, offset, length, &ctx.cancel)
                            .await?;
                        anyhow::ensure!(
                            !chunk.is_empty() && chunk.len() as u64 <= length,
                            "Invalid or truncated read: {}",
                            item.source.display()
                        );
                        tokio::select! {
                            result = writer.write_chunk(&chunk) => result?,
                            _ = ctx.cancel.cancelled() => anyhow::bail!("Operation cancelled"),
                        }
                        offset += chunk.len() as u64;
                        ctx.report(
                            offset,
                            item.size,
                            format!("Copying {}", item.source.display()),
                        );
                    }
                    ctx.check_cancel()?;
                    let after = source.transfer_metadata(&item.source).await?;
                    anyhow::ensure!(
                        !after.is_symlink
                            && !after.is_dir
                            && after.size == item.size
                            && after.modified == item.modified,
                        "Source changed while copying: {}",
                        item.source.display()
                    );
                    ensure_source_identity(source.as_ref(), item, "Source changed while copying")
                        .await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(error) = result {
                    writer.abort().await;
                    return Err(error);
                }
                let finish_result = tokio::select! {
                    result = writer.finish() => result,
                    _ = ctx.cancel.cancelled() => {
                        writer.abort().await;
                        anyhow::bail!("Operation cancelled");
                    }
                };
                if let Err(error) = finish_result {
                    writer.abort().await;
                    return Err(error);
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        result.with_context(|| {
            format!(
                "Copy to {} failed; incomplete destination items may remain",
                item.destination.display()
            )
        })?;
        ctx.report(
            (index + 1) as u64,
            total,
            format!("Copied {}", item.source.display()),
        );
    }
    ctx.check_cancel()?;
    source_reader.close().await;
    destination_writer.close().await;
    if move_items {
        for item in items.iter().filter(|item| !item.skipped) {
            ctx.check_cancel()?;
            let after = source.transfer_metadata(&item.source).await?;
            anyhow::ensure!(
                !after.is_symlink
                    && after.is_dir == item.directory
                    && after.size == item.size
                    && after.modified == item.modified,
                "Copies completed, but source deletion was skipped because the source changed before deletion: {}",
                item.source.display()
            );
            ensure_source_identity(
                source.as_ref(),
                item,
                "Copies completed, but source deletion was skipped because the source changed before deletion",
            )
            .await?;
        }
        // Delete only the entries that were copied; a new child appearing
        // during the transfer must not be removed by a recursive delete.
        for (index, item) in items.iter().enumerate().rev() {
            if protected[index] {
                continue;
            }
            ctx.check_cancel()?;
            let verify = async {
                let after = source.transfer_metadata(&item.source).await?;
                anyhow::ensure!(
                    !after.is_symlink
                        && after.is_dir == item.directory
                        && after.size == item.size
                        && after.modified == item.modified,
                    "source changed before deletion: {}",
                    item.source.display()
                );
                ensure_source_identity(
                    source.as_ref(),
                    item,
                    "source identity changed before deletion",
                )
                .await
            }
            .await;
            verify.with_context(|| {
                format!(
                    "Copies completed, but source deletion was skipped: {}",
                    item.source.display()
                )
            })?;
            source
                .delete_entry(&item.source, false, &ctx)
                .await
                .with_context(|| {
                    format!(
                        "Copies completed, but source deletion failed: {}",
                        item.source.display()
                    )
                })?;
        }
    }
    let skipped_roots: HashSet<_> = items
        .iter()
        .enumerate()
        .filter(|(index, item)| item.parent.is_none() && protected[*index])
        .map(|(_, item)| item.source.clone())
        .collect();
    let (skipped_sources, completed_sources) = sources
        .into_iter()
        .partition(|source| skipped_roots.contains(source));
    Ok(TransferReport {
        completed_sources,
        skipped_sources,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::{BackendKind, FileMetadata, TransferWriteSession};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    #[derive(Clone)]
    pub(crate) enum Entry {
        Directory,
        File(Vec<u8>),
        Symlink,
    }

    #[derive(Default)]
    pub(crate) struct MemoryBackend {
        pub entries: Arc<Mutex<BTreeMap<PathBuf, Entry>>>,
        pub fail_write: Mutex<Option<PathBuf>>,
        inject_on_delete: Mutex<Option<PathBuf>>,
        fail_delete: Mutex<Option<PathBuf>>,
        identity_calls: AtomicU64,
        swap_identity_on_call: AtomicU64,
        pub max_read: AtomicU64,
        kind: Option<BackendKind>,
        scope: String,
        finish_started: Option<Arc<tokio::sync::Notify>>,
    }

    struct MemoryWriter {
        entries: Arc<Mutex<BTreeMap<PathBuf, Entry>>>,
        path: PathBuf,
        finish_started: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl TransferWriteSession for MemoryWriter {
        async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
            let mut entries = self.entries.lock().unwrap();
            let Some(Entry::File(file)) = entries.get_mut(&self.path) else {
                anyhow::bail!("missing file");
            };
            file.extend_from_slice(data);
            Ok(())
        }
        async fn finish(&mut self) -> Result<()> {
            if let Some(started) = &self.finish_started {
                started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    impl MemoryBackend {
        pub fn insert(&self, path: &str, entry: Entry) {
            self.entries.lock().unwrap().insert(path.into(), entry);
        }
    }

    #[async_trait]
    impl StorageBackend for MemoryBackend {
        fn kind(&self) -> BackendKind {
            self.kind.unwrap_or(BackendKind::Rclone)
        }
        fn scope_id(&self) -> String {
            self.scope.clone()
        }
        fn supports_transfer_write(&self) -> bool {
            true
        }
        async fn list_directory(&self, path: &PathBuf) -> Result<Vec<FileMetadata>> {
            let paths: Vec<_> = self
                .entries
                .lock()
                .unwrap()
                .keys()
                .filter(|item| item.parent() == Some(path.as_path()))
                .cloned()
                .collect();
            let mut result = Vec::new();
            for path in paths {
                result.push(self.get_metadata(&path).await?);
            }
            Ok(result)
        }
        async fn get_metadata(&self, path: &PathBuf) -> Result<FileMetadata> {
            let entry = self
                .entries
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .context("missing")?;
            Ok(FileMetadata {
                path: path.clone(),
                display_name: None,
                size: match &entry {
                    Entry::File(data) => data.len() as u64,
                    _ => 0,
                },
                is_dir: matches!(entry, Entry::Directory),
                is_symlink: matches!(entry, Entry::Symlink),
                modified: None,
                hash: None,
            })
        }
        async fn transfer_source_identity(
            &self,
            _path: &PathBuf,
        ) -> Result<Option<crate::core::TransferSourceIdentity>> {
            let call = self.identity_calls.fetch_add(1, Ordering::Relaxed) + 1;
            let swap = self.swap_identity_on_call.load(Ordering::Relaxed);
            let generation = if swap > 0 && call >= swap { 2 } else { 1 };
            Ok(Some(crate::core::TransferSourceIdentity(format!(
                "memory-{generation}"
            ))))
        }
        async fn calculate_hash(&self, _: &PathBuf) -> Result<String> {
            anyhow::bail!("unused")
        }
        async fn read_file(&self, _: &PathBuf) -> Result<Vec<u8>> {
            anyhow::bail!("unbounded read")
        }
        async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
            self.max_read.fetch_max(length, Ordering::Relaxed);
            let entries = self.entries.lock().unwrap();
            let Some(Entry::File(data)) = entries.get(path) else {
                anyhow::bail!("not a file")
            };
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(length as usize).min(data.len());
            Ok(data[start..end].to_vec())
        }
        async fn write_file(&self, _: &PathBuf, _: &[u8]) -> Result<()> {
            anyhow::bail!("unsafe write")
        }
        async fn begin_transfer_write(
            &self,
            path: &PathBuf,
        ) -> Result<Box<dyn TransferWriteSession>> {
            if self.fail_write.lock().unwrap().as_ref() == Some(path) {
                anyhow::bail!("injected write failure");
            }
            let mut entries = self.entries.lock().unwrap();
            anyhow::ensure!(!entries.contains_key(path), "already exists");
            entries.insert(path.clone(), Entry::File(Vec::new()));
            Ok(Box::new(MemoryWriter {
                entries: self.entries.clone(),
                path: path.clone(),
                finish_started: self.finish_started.clone(),
            }))
        }
        async fn delete_file(&self, _: &PathBuf) -> Result<()> {
            anyhow::bail!("unused")
        }
        async fn create_dir(&self, path: &PathBuf, _: bool) -> Result<()> {
            let mut entries = self.entries.lock().unwrap();
            anyhow::ensure!(!entries.contains_key(path), "already exists");
            entries.insert(path.clone(), Entry::Directory);
            Ok(())
        }
        async fn delete_entry(
            &self,
            path: &PathBuf,
            recursive: bool,
            _: &OperationContext,
        ) -> Result<()> {
            if self.fail_delete.lock().unwrap().as_deref() == Some(path.as_path()) {
                anyhow::bail!("injected delete failure");
            }
            let mut entries = self.entries.lock().unwrap();
            if let Some(new_child) = self.inject_on_delete.lock().unwrap().take() {
                entries.insert(new_child, Entry::File(b"new".to_vec()));
            }
            anyhow::ensure!(
                recursive
                    || !entries
                        .keys()
                        .any(|item| item != path && item.starts_with(path)),
                "directory not empty"
            );
            entries.retain(|item, _| item != path && (!recursive || !item.starts_with(path)));
            Ok(())
        }
    }

    fn setup() -> (Arc<MemoryBackend>, Arc<MemoryBackend>) {
        let src = Arc::new(MemoryBackend::default());
        let dst = Arc::new(MemoryBackend::default());
        src.insert("/src", Entry::Directory);
        dst.insert("/dst", Entry::Directory);
        (src, dst)
    }

    #[tokio::test]
    async fn nested_conflicts_save_as_and_skip_move_preserve_ancestors() -> Result<()> {
        let (src, dst) = setup();
        src.insert("/src/folder", Entry::Directory);
        src.insert("/src/folder/a", Entry::File(b"a".to_vec()));
        src.insert("/src/folder/b", Entry::File(b"b".to_vec()));
        dst.insert("/dst/folder", Entry::Directory);
        dst.insert("/dst/folder/a", Entry::Symlink);
        dst.insert("/dst/folder/b", Entry::File(b"old".to_vec()));
        let resolver: ConflictResolver = Arc::new(|prompt| {
            Box::pin(async move {
                let conflicts = prompt.conflicts;
                assert_eq!(conflicts.len(), 2);
                Ok(conflicts
                    .into_iter()
                    .map(|conflict| {
                        assert!(!conflict.can_overwrite);
                        if conflict.source.ends_with("a") {
                            assert!(conflict.destination_is_symlink);
                            assert!(!conflict.destination_is_directory);
                            ConflictDecision::SaveAs("/dst/folder/saved".into())
                        } else {
                            ConflictDecision::Skip
                        }
                    })
                    .collect())
            })
        });
        transfer_with_resolver(
            src.clone(),
            dst.clone(),
            vec!["/src/folder".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        let source = src.entries.lock().unwrap();
        assert!(source.contains_key(&PathBuf::from("/src/folder")));
        assert!(source.contains_key(&PathBuf::from("/src/folder/b")));
        assert!(!source.contains_key(&PathBuf::from("/src/folder/a")));
        let destination = dst.entries.lock().unwrap();
        assert!(matches!(
            destination.get(&PathBuf::from("/dst/folder/a")),
            Some(Entry::Symlink)
        ));
        assert!(
            matches!(destination.get(&PathBuf::from("/dst/folder/saved")), Some(Entry::File(data)) if data == b"a")
        );
        assert!(
            matches!(destination.get(&PathBuf::from("/dst/folder/b")), Some(Entry::File(data)) if data == b"old")
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_conflict_decisions_write_nothing() {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"a".to_vec()));
        dst.insert("/dst/a", Entry::Symlink);
        for decision in [
            ConflictDecision::Overwrite,
            ConflictDecision::SaveAs("/outside/file".into()),
            ConflictDecision::SaveAs("/dst/a".into()),
        ] {
            let resolver: ConflictResolver = Arc::new(move |_| {
                let decision = decision.clone();
                Box::pin(async move { Ok(vec![decision]) })
            });
            assert!(transfer_with_resolver(
                src.clone(),
                dst.clone(),
                vec!["/src/a".into()],
                "/dst".into(),
                false,
                OperationContext::new(CancellationToken::new()),
                Some(resolver)
            )
            .await
            .is_err());
        }
        assert_eq!(dst.entries.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn save_as_directory_does_not_follow_conflicting_symlink() -> Result<()> {
        let (src, dst) = setup();
        src.insert("/src/folder", Entry::Directory);
        src.insert("/src/folder/file", Entry::File(b"data".to_vec()));
        dst.insert("/dst/folder", Entry::Symlink);
        let resolver: ConflictResolver = Arc::new(|prompt| {
            let conflicts = prompt.conflicts;
            assert_eq!(conflicts.len(), 1);
            assert!(!conflicts[0].can_overwrite);
            assert!(conflicts[0].source_is_directory);
            assert!(conflicts[0].destination_is_symlink);
            Box::pin(async { Ok(vec![ConflictDecision::SaveAs("/dst/alternate".into())]) })
        });
        transfer_with_resolver(
            src,
            dst.clone(),
            vec!["/src/folder".into()],
            "/dst".into(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        let entries = dst.entries.lock().unwrap();
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/folder")),
            Some(Entry::Symlink)
        ));
        assert!(
            matches!(entries.get(&PathBuf::from("/dst/alternate/file")), Some(Entry::File(data)) if data == b"data")
        );
        Ok(())
    }

    #[tokio::test]
    async fn multi_root_move_reports_and_preserves_partial_roots() -> Result<()> {
        let (src, dst) = setup();
        for root in ["one", "two"] {
            src.insert(&format!("/src/{root}"), Entry::Directory);
            src.insert(&format!("/src/{root}/copy"), Entry::File(b"copy".to_vec()));
            dst.insert(&format!("/dst/{root}"), Entry::Directory);
        }
        src.insert("/src/one/skip", Entry::File(b"skip".to_vec()));
        dst.insert("/dst/one/skip", Entry::Symlink);
        let resolver: ConflictResolver =
            Arc::new(|_| Box::pin(async { Ok(vec![ConflictDecision::Skip]) }));
        let report = transfer_with_resolver(
            src.clone(),
            dst,
            vec!["/src/one".into(), "/src/two".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(report.completed_sources, vec![PathBuf::from("/src/two")]);
        assert_eq!(report.skipped_sources, vec![PathBuf::from("/src/one")]);
        let entries = src.entries.lock().unwrap();
        assert!(entries.contains_key(&PathBuf::from("/src/one")));
        assert!(entries.contains_key(&PathBuf::from("/src/one/skip")));
        assert!(!entries.contains_key(&PathBuf::from("/src/one/copy")));
        assert!(!entries.contains_key(&PathBuf::from("/src/two")));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn many_local_conflicts_do_not_retain_file_descriptors() -> Result<()> {
        use crate::core::local::LocalBackend;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        for i in 0..256 {
            std::fs::write(src.join(format!("{i}")), b"new")?;
            std::fs::write(dst.join(format!("{i}")), b"old")?;
        }
        let before = std::fs::read_dir("/proc/self/fd")?.count();
        let resolver: ConflictResolver = Arc::new(move |prompt| {
            let conflicts = prompt.conflicts;
            assert_eq!(conflicts.len(), 256);
            let after = std::fs::read_dir("/proc/self/fd").unwrap().count();
            assert!(
                after < before + 64,
                "open descriptors grew from {before} to {after}"
            );
            Box::pin(async move { Ok(vec![ConflictDecision::Skip; conflicts.len()]) })
        });
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let sources = (0..256).map(|i| src.join(format!("{i}"))).collect();
        let report = transfer_with_resolver(
            backend.clone(),
            backend,
            sources,
            dst,
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(report.skipped_sources.len(), 256);
        Ok(())
    }

    #[tokio::test]
    async fn newly_appearing_destination_is_not_replaced_or_source_deleted() {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"a".to_vec()));
        src.insert("/src/b", Entry::File(b"b".to_vec()));
        dst.insert("/dst/a", Entry::Symlink);
        let target = dst.clone();
        let resolver: ConflictResolver = Arc::new(move |_| {
            target.insert("/dst/b", Entry::Symlink);
            Box::pin(async { Ok(vec![ConflictDecision::Skip]) })
        });
        assert!(transfer_with_resolver(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into(), "/src/b".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await
        .is_err());
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/b")));
        assert!(matches!(
            dst.entries.lock().unwrap().get(&PathBuf::from("/dst/b")),
            Some(Entry::Symlink)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_overwrite_detects_symlink_replacement() -> Result<()> {
        use crate::core::local::LocalBackend;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let victim = dir.path().join("victim");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        std::fs::write(src.join("file"), b"new")?;
        std::fs::write(dst.join("file"), b"old")?;
        std::fs::write(&victim, b"victim")?;
        let destination = dst.join("file");
        let resolver: ConflictResolver = Arc::new(move |prompt| {
            assert!(prompt.conflicts[0].can_overwrite);
            std::fs::remove_file(&destination).unwrap();
            symlink(&victim, &destination).unwrap();
            Box::pin(async { Ok(vec![ConflictDecision::Overwrite]) })
        });
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        assert!(transfer_with_resolver(
            backend.clone(),
            backend,
            vec![src.join("file")],
            dst.clone(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver)
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(dir.path().join("victim"))?, b"victim");
        assert!(std::fs::symlink_metadata(dst.join("file"))?
            .file_type()
            .is_symlink());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_overwrite_detects_parent_replaced_by_symlink() -> Result<()> {
        use crate::core::local::LocalBackend;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let moved = dir.path().join("moved");
        let victim = dir.path().join("victim");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        std::fs::create_dir(&victim)?;
        std::fs::write(src.join("file"), b"new")?;
        std::fs::write(dst.join("file"), b"old")?;
        std::fs::write(victim.join("file"), b"victim")?;
        let dst_for_resolver = dst.clone();
        let moved_for_resolver = moved.clone();
        let victim_for_resolver = victim.clone();
        let resolver: ConflictResolver = Arc::new(move |_| {
            std::fs::rename(&dst_for_resolver, &moved_for_resolver).unwrap();
            symlink(&victim_for_resolver, &dst_for_resolver).unwrap();
            Box::pin(async { Ok(vec![ConflictDecision::Overwrite]) })
        });
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        assert!(transfer_with_resolver(
            backend.clone(),
            backend,
            vec![src.join("file")],
            dst,
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(moved.join("file"))?, b"old");
        assert_eq!(std::fs::read(victim.join("file"))?, b"victim");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_overwrite_rejects_modified_regular_file() -> Result<()> {
        use crate::core::local::LocalBackend;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        std::fs::write(src.join("file"), b"new")?;
        std::fs::write(dst.join("file"), b"old")?;
        let changed = dst.join("file");
        let resolver: ConflictResolver = Arc::new(move |_| {
            std::fs::write(&changed, b"changed").unwrap();
            Box::pin(async { Ok(vec![ConflictDecision::Overwrite]) })
        });
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        assert!(transfer_with_resolver(
            backend.clone(),
            backend,
            vec![src.join("file")],
            dst.clone(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver)
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(dst.join("file"))?, b"changed");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_overwrites_regular_file_and_follows_symlink_parent_with_nofollow_final(
    ) -> Result<()> {
        use crate::core::local::LocalBackend;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir(&src)?;
        std::fs::create_dir(&dst)?;
        std::fs::write(src.join("file"), b"new")?;
        std::fs::write(dst.join("file"), b"old")?;
        let resolver: ConflictResolver = Arc::new(|prompt| {
            assert!(prompt.conflicts[0].can_overwrite);
            Box::pin(async { Ok(vec![ConflictDecision::Overwrite]) })
        });
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        transfer_with_resolver(
            backend.clone(),
            backend.clone(),
            vec![src.join("file")],
            dst.clone(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(std::fs::read(dst.join("file"))?, b"new");

        // Parent symlink components are followed (for example /tmp), but the
        // final component is opened without following symlinks.
        let link = dir.path().join("link");
        symlink(&dst, &link)?;
        let mut writer = backend.begin_transfer_write(&link.join("other")).await?;
        writer.write_chunk(b"created").await?;
        writer.finish().await?;
        assert_eq!(std::fs::read(dst.join("other"))?, b"created");
        assert!(backend
            .begin_transfer_write(&link.join("other"))
            .await
            .is_err());

        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"old")?;
        symlink(&victim, dst.join("final-link"))?;
        assert!(backend
            .begin_transfer_write(&link.join("final-link"))
            .await
            .is_err());
        assert_eq!(std::fs::read(&victim)?, b"old");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_native_copy_and_move_reject_nested_destination_symlinks() -> Result<()> {
        use crate::core::local::LocalBackend;
        use crate::core::{CopyOptions, MoveOptions};
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("src");
        let destination = dir.path().join("dst");
        let victim = dir.path().join("victim");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(&destination)?;
        std::fs::write(source.join("file"), b"new")?;
        std::fs::write(&victim, b"old")?;
        symlink(&victim, destination.join("file"))?;
        let backend = LocalBackend;
        let ctx = OperationContext::new(CancellationToken::new());
        assert!(backend
            .copy_entry(
                &source,
                &destination,
                &CopyOptions {
                    overwrite: true,
                    recursive: true
                },
                &ctx
            )
            .await
            .is_err());
        assert!(backend
            .move_entry(
                &source,
                &destination,
                &MoveOptions { overwrite: true },
                &ctx
            )
            .await
            .is_err());
        assert_eq!(std::fs::read(victim)?, b"old");
        assert!(source.join("file").exists());
        assert!(std::fs::symlink_metadata(destination.join("file"))?
            .file_type()
            .is_symlink());
        Ok(())
    }

    #[tokio::test]
    async fn transfer_single_item_to_new_explicit_name() -> Result<()> {
        let (source, destination) = setup();
        source.insert("/src/original", Entry::File(b"contents".to_vec()));
        transfer(
            source.clone(),
            destination.clone(),
            vec!["/src/original".into()],
            "/dst/renamed".into(),
            false,
            OperationContext::new(CancellationToken::new()),
        )
        .await?;
        assert!(matches!(
            destination.entries.lock().unwrap().get(&PathBuf::from("/dst/renamed")),
            Some(Entry::File(data)) if data == b"contents"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn transfer_explicit_name_never_replaces_existing_entry() -> Result<()> {
        let (source, destination) = setup();
        source.insert("/src/original", Entry::File(b"contents".to_vec()));
        destination.insert("/dst/existing", Entry::Symlink);
        assert!(transfer(
            source,
            destination.clone(),
            vec!["/src/original".into()],
            "/dst/existing".into(),
            false,
            OperationContext::new(CancellationToken::new()),
        )
        .await
        .is_err());
        assert!(matches!(
            destination
                .entries
                .lock()
                .unwrap()
                .get(&PathBuf::from("/dst/existing")),
            Some(Entry::Symlink)
        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn same_backend_move_uses_atomic_no_replace_when_available() -> Result<()> {
        use crate::core::local::LocalBackend;
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let src_dir = dir.path().join("source");
        let dst_dir = dir.path().join("destination");
        tokio::fs::create_dir(&src_dir).await?;
        tokio::fs::create_dir(&dst_dir).await?;
        let src = src_dir.join("file");
        let dst = dst_dir.join("file");
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let other_local: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let ctx = OperationContext::new(CancellationToken::new());

        let probe_src = src_dir.join("probe");
        let probe_dst = dst_dir.join("probe");
        tokio::fs::write(&probe_src, b"probe").await?;
        if !backend
            .try_atomic_move_no_replace(&probe_src, &probe_dst, &ctx)
            .await?
        {
            return Ok(());
        }
        tokio::fs::write(&src, b"source").await?;
        let inode = std::fs::metadata(&src)?.ino();
        transfer(
            Arc::clone(&backend),
            other_local,
            vec![src.clone()],
            dst_dir,
            true,
            ctx.clone(),
        )
        .await?;
        assert_eq!(std::fs::metadata(&dst)?.ino(), inode);
        assert!(!src.exists());

        tokio::fs::write(&src, b"new source").await?;
        assert!(backend
            .try_atomic_move_no_replace(&src, &dst, &ctx)
            .await
            .is_err());
        assert_eq!(tokio::fs::read(&src).await?, b"new source");
        assert_eq!(tokio::fs::read(&dst).await?, b"source");
        Ok(())
    }

    #[tokio::test]
    async fn transfer_copies_nested_entries_in_chunks_and_moves_after_copy() -> Result<()> {
        let (src, dst) = setup();
        let bytes = vec![42; CHUNK_BYTES as usize + 11];
        src.insert("/src/folder", Entry::Directory);
        src.insert("/src/folder/empty", Entry::Directory);
        src.insert("/src/folder/file", Entry::File(bytes.clone()));
        transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/folder".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
        )
        .await?;
        let entries = dst.entries.lock().unwrap();
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/folder/empty")),
            Some(Entry::Directory)
        ));
        assert!(
            matches!(entries.get(&PathBuf::from("/dst/folder/file")), Some(Entry::File(data)) if data == &bytes)
        );
        assert!(!src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/folder")));
        assert!(src.max_read.load(Ordering::Relaxed) <= CHUNK_BYTES);
        Ok(())
    }

    #[tokio::test]
    async fn transfer_accepts_files_larger_than_eight_mebibytes() -> Result<()> {
        let (src, dst) = setup();
        let bytes = vec![3; 8 * 1024 * 1024 + 17];
        src.insert("/src/large", Entry::File(bytes.clone()));
        transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/large".into()],
            "/dst".into(),
            false,
            OperationContext::new(CancellationToken::new()),
        )
        .await?;
        assert!(
            matches!(dst.entries.lock().unwrap().get(&PathBuf::from("/dst/large")), Some(Entry::File(data)) if data == &bytes)
        );
        assert!(src.max_read.load(Ordering::Relaxed) <= CHUNK_BYTES);
        Ok(())
    }

    #[tokio::test]
    async fn transfer_rejects_parent_paths_and_same_ssh_scope_descendants() {
        let src = Arc::new(MemoryBackend {
            kind: Some(BackendKind::Ssh),
            scope: "ssh://alice@host:22".into(),
            ..Default::default()
        });
        let dst = Arc::new(MemoryBackend {
            kind: Some(BackendKind::Ssh),
            scope: "ssh://alice@host:22".into(),
            ..Default::default()
        });
        src.insert("/src/folder", Entry::Directory);
        dst.insert("/src/folder/sub", Entry::Directory);
        let ctx = || OperationContext::new(CancellationToken::new());
        assert!(transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/folder".into()],
            "/src/folder/sub".into(),
            false,
            ctx()
        )
        .await
        .is_err());
        assert!(transfer(
            src,
            dst,
            vec!["/src/folder".into()],
            "/src/folder/sub/..".into(),
            false,
            ctx()
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn transfer_move_preserves_source_when_identity_changes_before_delete() -> Result<()> {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"data".to_vec()));
        src.swap_identity_on_call.store(4, Ordering::Relaxed);
        let error = transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
        )
        .await
        .expect_err("identity change must keep the source");
        let message = format!("{:#}", error);
        assert!(message.contains("Copies completed"), "message: {message}");
        assert!(
            message.contains("source identity changed"),
            "message: {message}"
        );
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/a")));
        assert!(matches!(
            dst.entries.lock().unwrap().get(&PathBuf::from("/dst/a")),
            Some(Entry::File(data)) if data == b"data"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn transfer_reports_copy_completed_when_source_deletion_fails() -> Result<()> {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"data".to_vec()));
        *src.fail_delete.lock().unwrap() = Some("/src/a".into());
        let error = transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new()),
        )
        .await
        .expect_err("delete failure must be reported");
        let message = format!("{:#}", error);
        assert!(
            message.contains("Copies completed, but source deletion failed"),
            "message: {message}"
        );
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/a")));
        assert!(matches!(
            dst.entries.lock().unwrap().get(&PathBuf::from("/dst/a")),
            Some(Entry::File(data)) if data == b"data"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn transfer_cancels_a_blocked_finish_without_deleting_source() {
        let src = Arc::new(MemoryBackend::default());
        let started = Arc::new(tokio::sync::Notify::new());
        let dst = Arc::new(MemoryBackend {
            finish_started: Some(started.clone()),
            ..Default::default()
        });
        src.insert("/src/file", Entry::File(b"data".to_vec()));
        dst.insert("/dst", Entry::Directory);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(transfer(
            src.clone(),
            dst,
            vec!["/src/file".into()],
            "/dst".into(),
            true,
            OperationContext::new(cancel.clone()),
        ));
        started.notified().await;
        cancel.cancel();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/file")));
    }

    #[tokio::test]
    async fn transfer_move_does_not_delete_new_children() {
        let (src, dst) = setup();
        src.insert("/src/folder", Entry::Directory);
        src.insert("/src/folder/copied", Entry::File(b"old".to_vec()));
        *src.inject_on_delete.lock().unwrap() = Some("/src/folder/new".into());
        assert!(transfer(
            src.clone(),
            dst,
            vec!["/src/folder".into()],
            "/dst".into(),
            true,
            OperationContext::new(CancellationToken::new())
        )
        .await
        .is_err());
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/folder/new")));
    }

    #[tokio::test]
    async fn transfer_failure_collision_symlink_and_cancel_preserve_sources() {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"a".to_vec()));
        src.insert("/src/b", Entry::File(b"b".to_vec()));
        *dst.fail_write.lock().unwrap() = Some("/dst/a".into());
        let ctx = || OperationContext::new(CancellationToken::new());
        let sources = vec!["/src/a".into(), "/src/b".into()];
        assert!(transfer(
            src.clone(),
            dst.clone(),
            sources.clone(),
            "/dst".into(),
            true,
            ctx()
        )
        .await
        .is_err());
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/b")));
        assert!(dst
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/dst/b")));
        *dst.fail_write.lock().unwrap() = None;
        assert!(transfer(
            src.clone(),
            dst.clone(),
            sources,
            "/dst".into(),
            true,
            ctx()
        )
        .await
        .is_err());
        src.insert("/src/link", Entry::Symlink);
        assert!(transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/link".into()],
            "/dst".into(),
            true,
            ctx()
        )
        .await
        .is_err());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(transfer(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into()],
            "/dst".into(),
            true,
            OperationContext::new(cancelled)
        )
        .await
        .is_err());
        assert!(src
            .entries
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from("/src/a")));
    }

    #[test]
    fn transfer_basename_validation_is_backend_specific() {
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;

        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new("ok")).is_ok());
        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new("back\\slash")).is_ok());
        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new("a/b")).is_err());
        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new("")).is_err());
        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new(".")).is_err());
        assert!(validate_transfer_basename(BackendKind::Local, OsStr::new("..")).is_err());
        assert!(validate_transfer_basename(BackendKind::Ssh, OsStr::new("a\\b")).is_ok());
        assert!(validate_transfer_basename(BackendKind::Ssh, OsStr::new("a/b")).is_err());
        assert!(validate_transfer_basename(BackendKind::Rclone, OsStr::new("a\\b")).is_ok());
        assert!(validate_transfer_basename(BackendKind::Rclone, OsStr::new("a/b")).is_err());
        assert!(validate_transfer_basename(BackendKind::OneDrive, OsStr::new("ok.txt")).is_ok());
        assert!(validate_transfer_basename(BackendKind::OneDrive, OsStr::new("a/b")).is_err());
        assert!(validate_transfer_basename(BackendKind::OneDrive, OsStr::new("a\\b")).is_err());
        assert!(validate_transfer_basename(BackendKind::OneDrive, OsStr::new("a:b")).is_err());
        assert!(
            validate_transfer_basename(BackendKind::OneDrive, OsStr::new("trailing.")).is_err()
        );
        assert!(
            validate_transfer_basename(BackendKind::OneDrive, OsStr::new("trailing ")).is_err()
        );
        assert!(
            validate_transfer_basename(BackendKind::OneDrive, OsStr::new("bad\nname")).is_err()
        );
        #[cfg(unix)]
        {
            let non_utf8 = OsString::from_vec(vec![b'f', 0xff]);
            assert!(validate_transfer_basename(BackendKind::Local, &non_utf8).is_ok());
            assert!(validate_transfer_basename(BackendKind::Ssh, &non_utf8).is_ok());
            assert!(validate_transfer_basename(BackendKind::Rclone, &non_utf8).is_ok());
            assert!(validate_transfer_basename(BackendKind::OneDrive, &non_utf8).is_err());
            let nul = OsString::from_vec(vec![b'a', 0, b'b']);
            assert!(validate_transfer_basename(BackendKind::Local, &nul).is_err());
        }
    }

    #[tokio::test]
    async fn save_as_invalid_backend_name_is_revalidated_and_restores_previous_decisions(
    ) -> Result<()> {
        let src = Arc::new(MemoryBackend::default());
        let dst = Arc::new(MemoryBackend {
            kind: Some(BackendKind::OneDrive),
            ..Default::default()
        });
        src.insert("/src/a", Entry::File(b"a".to_vec()));
        dst.insert("/dst", Entry::Directory);
        dst.insert("/dst/a", Entry::File(b"old".to_vec()));
        let rounds = Arc::new(Mutex::new(0usize));
        let rounds_for_resolver = Arc::clone(&rounds);
        let resolver: ConflictResolver = Arc::new(move |prompt| {
            let rounds_for_resolver = Arc::clone(&rounds_for_resolver);
            Box::pin(async move {
                let mut round = rounds_for_resolver.lock().unwrap();
                *round += 1;
                match *round {
                    1 => {
                        assert!(prompt.previous.is_none());
                        assert!(prompt.message.is_none());
                        Ok(vec![ConflictDecision::SaveAs("/dst/bad\\name".into())])
                    }
                    2 => {
                        assert_eq!(
                            prompt.previous,
                            Some(vec![ConflictDecision::SaveAs("/dst/bad\\name".into())])
                        );
                        assert!(prompt
                            .message
                            .as_deref()
                            .is_some_and(|message| message.contains("Invalid save-as filename")));
                        Ok(vec![ConflictDecision::SaveAs("/dst/saved".into())])
                    }
                    other => panic!("unexpected conflict round {other}"),
                }
            })
        });
        transfer_with_resolver(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into()],
            "/dst".into(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(*rounds.lock().unwrap(), 2);
        let entries = dst.entries.lock().unwrap();
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/saved")),
            Some(Entry::File(data)) if data == b"a"
        ));
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/a")),
            Some(Entry::File(data)) if data == b"old"
        ));
        assert!(entries.contains_key(&PathBuf::from("/dst")));
        Ok(())
    }

    #[tokio::test]
    async fn save_as_collision_with_later_item_reprompts_and_restores_decisions() -> Result<()> {
        let (src, dst) = setup();
        src.insert("/src/a", Entry::File(b"a".to_vec()));
        src.insert("/src/b", Entry::File(b"b".to_vec()));
        dst.insert("/dst/a", Entry::File(b"old-a".to_vec()));
        dst.insert("/dst/b", Entry::File(b"old-b".to_vec()));
        let rounds = Arc::new(Mutex::new(0usize));
        let rounds_for_resolver = Arc::clone(&rounds);
        let resolver: ConflictResolver = Arc::new(move |prompt| {
            let rounds_for_resolver = Arc::clone(&rounds_for_resolver);
            Box::pin(async move {
                let mut round = rounds_for_resolver.lock().unwrap();
                *round += 1;
                assert_eq!(prompt.conflicts.len(), 2);
                match *round {
                    1 => {
                        assert!(prompt.previous.is_none());
                        Ok(prompt
                            .conflicts
                            .iter()
                            .map(|_| ConflictDecision::SaveAs("/dst/same".into()))
                            .collect())
                    }
                    2 => {
                        assert_eq!(
                            prompt.previous,
                            Some(vec![
                                ConflictDecision::SaveAs("/dst/same".into()),
                                ConflictDecision::SaveAs("/dst/same".into()),
                            ])
                        );
                        assert!(prompt
                            .message
                            .as_deref()
                            .is_some_and(|message| message.contains("collide")));
                        Ok(prompt
                            .conflicts
                            .iter()
                            .map(|conflict| {
                                if conflict.source.ends_with("a") {
                                    ConflictDecision::SaveAs("/dst/saved-a".into())
                                } else {
                                    ConflictDecision::SaveAs("/dst/saved-b".into())
                                }
                            })
                            .collect())
                    }
                    other => panic!("unexpected conflict round {other}"),
                }
            })
        });
        transfer_with_resolver(
            src.clone(),
            dst.clone(),
            vec!["/src/a".into(), "/src/b".into()],
            "/dst".into(),
            false,
            OperationContext::new(CancellationToken::new()),
            Some(resolver),
        )
        .await?;
        assert_eq!(*rounds.lock().unwrap(), 2);
        let entries = dst.entries.lock().unwrap();
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/saved-a")),
            Some(Entry::File(data)) if data == b"a"
        ));
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/saved-b")),
            Some(Entry::File(data)) if data == b"b"
        ));
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/a")),
            Some(Entry::File(data)) if data == b"old-a"
        ));
        assert!(matches!(
            entries.get(&PathBuf::from("/dst/b")),
            Some(Entry::File(data)) if data == b"old-b"
        ));
        Ok(())
    }
}
