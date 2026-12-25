use crate::core::StorageBackend;
use anyhow::{anyhow, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    Tar,
    Gzip,
    Zstd,
    Xz,
    Bzip2,
}

fn archive_format(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".zip") {
        Some(ArchiveFormat::Zip)
    } else if name.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(ArchiveFormat::Gzip)
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        Some(ArchiveFormat::Zstd)
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        Some(ArchiveFormat::Xz)
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz") || name.ends_with(".tbz2") {
        Some(ArchiveFormat::Bzip2)
    } else {
        None
    }
}

pub fn is_archive_preview(path: &Path) -> bool {
    archive_format(path).is_some()
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
}

pub async fn list_archive_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
) -> Result<String> {
    let cancel = CancellationToken::new();
    list_archive_contents_cancellable(backend, path, size, &cancel).await
}

pub async fn list_archive_contents_cancellable(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
    cancel: &CancellationToken,
) -> Result<String> {
    match archive_format(path) {
        Some(ArchiveFormat::Zip) => list_zip_contents(backend, path, size, cancel).await,
        Some(ArchiveFormat::Tar) => list_tar_contents(backend, path, size, cancel).await,
        Some(format) => list_compressed_tar_contents(backend, path, size, cancel, format).await,
        _ => Err(anyhow!("Unsupported archive format")),
    }
}

const ZIP_EOCD_SIZE: usize = 22;
const ZIP_MAX_COMMENT: u64 = 65_535;
const ZIP_TAIL_READ_LIMIT: u64 = ZIP_EOCD_SIZE as u64 + ZIP_MAX_COMMENT;
const ZIP_CD_CHUNK_SIZE: u64 = 64 * 1024;
const ZIP_CD_READ_BUDGET: u64 = 512 * 1024;
const ZIP_MAX_ENTRIES: usize = 1000;
const ZIP_OUTPUT_BUDGET: usize = 128 * 1024;
const ARCHIVE_MAX_ENTRIES: usize = 1000;
const ARCHIVE_OUTPUT_BUDGET: usize = 128 * 1024;
const TAR_COMPRESSED_READ_LIMIT: u64 = 1024 * 1024;
const TAR_DECOMPRESSED_LIMIT: usize = 1024 * 1024;
const ZSTD_WINDOW_LOG_MAX: u32 = 25;
const XZ_MEMORY_LIMIT_KIB: u32 = 32 * 1024;

struct ZipCdReader<'a> {
    backend: &'a dyn StorageBackend,
    path: &'a PathBuf,
    pos: u64,
    cd_end: u64,
    fetched: u64,
    budget: u64,
    buf_start: u64,
    buf: Vec<u8>,
    cancel: &'a CancellationToken,
}

impl<'a> ZipCdReader<'a> {
    fn new(
        backend: &'a dyn StorageBackend,
        path: &'a PathBuf,
        cd_offset: u64,
        cd_end: u64,
        cancel: &'a CancellationToken,
    ) -> Self {
        Self {
            backend,
            path,
            pos: cd_offset,
            cd_end,
            fetched: 0,
            budget: ZIP_CD_READ_BUDGET,
            buf_start: 0,
            buf: Vec::new(),
            cancel,
        }
    }

    async fn read_vec(&mut self, len: usize) -> Result<Option<Vec<u8>>> {
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        if self.cancel.is_cancelled() {
            anyhow::bail!("Archive preview cancelled");
        }
        let start = self.pos;
        let end = start
            .checked_add(len as u64)
            .ok_or_else(|| anyhow!("ZIP central directory offset overflow"))?;
        if end > self.cd_end {
            anyhow::bail!("ZIP central directory is truncated");
        }
        let buffered_end = self.buf_start.saturating_add(self.buf.len() as u64);
        if start >= self.buf_start && end <= buffered_end {
            let begin = (start - self.buf_start) as usize;
            let data = self.buf[begin..begin + len].to_vec();
            self.pos = end;
            return Ok(Some(data));
        }
        let remaining = self.budget.saturating_sub(self.fetched);
        if remaining < len as u64 {
            return Ok(None);
        }
        let available = self.cd_end.saturating_sub(start);
        let request = available
            .min(remaining)
            .min(ZIP_CD_CHUNK_SIZE.max(len as u64));
        let data = self.backend.read_range(self.path, start, request).await?;
        if data.len() < len {
            anyhow::bail!("ZIP central directory is truncated or unreadable");
        }
        self.fetched = self.fetched.saturating_add(data.len() as u64);
        self.buf_start = start;
        self.buf = data;
        self.pos = end;
        Ok(Some(self.buf[..len].to_vec()))
    }

    async fn skip(&mut self, len: u64) -> Result<()> {
        let next = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("ZIP central directory offset overflow"))?;
        if next > self.cd_end {
            anyhow::bail!("ZIP central directory entry extends past directory end");
        }
        self.pos = next;
        Ok(())
    }
}

async fn list_zip_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
    cancel: &CancellationToken,
) -> Result<String> {
    if cancel.is_cancelled() {
        anyhow::bail!("Archive preview cancelled");
    }
    if size < ZIP_EOCD_SIZE as u64 {
        return Err(anyhow!("Invalid ZIP: file is too small for EOCD"));
    }
    let read_size = size.min(ZIP_TAIL_READ_LIMIT);
    let offset = size.saturating_sub(read_size);
    let data = backend.read_range(path, offset, read_size).await?;
    if data.len() < ZIP_EOCD_SIZE {
        return Err(anyhow!("Invalid ZIP: failed to read EOCD"));
    }

    let mut eocd_pos = None;
    for i in (0..=data.len().saturating_sub(ZIP_EOCD_SIZE)).rev() {
        if &data[i..i + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes(data[i + 20..i + 22].try_into()?) as usize;
            if i + ZIP_EOCD_SIZE + comment_len == data.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| anyhow!("EOCD not found"))?;
    let eocd = &data[eocd_pos..eocd_pos + ZIP_EOCD_SIZE];
    let disk_number = u16::from_le_bytes(eocd[4..6].try_into()?);
    let cd_start_disk = u16::from_le_bytes(eocd[6..8].try_into()?);
    let entries_on_disk = u16::from_le_bytes(eocd[8..10].try_into()?);
    let total_entries = u16::from_le_bytes(eocd[10..12].try_into()?);
    let cd_size = u32::from_le_bytes(eocd[12..16].try_into()?);
    let cd_offset = u32::from_le_bytes(eocd[16..20].try_into()?);

    if disk_number == 0xFFFF
        || cd_start_disk == 0xFFFF
        || entries_on_disk == 0xFFFF
        || total_entries == 0xFFFF
        || cd_size == 0xFFFF_FFFF
        || cd_offset == 0xFFFF_FFFF
    {
        anyhow::bail!("ZIP64 archives are not supported");
    }
    if disk_number != 0 || cd_start_disk != 0 || entries_on_disk != total_entries {
        anyhow::bail!("Multi-disk ZIP archives are not supported");
    }
    if total_entries == 0 && cd_size == 0 {
        return Ok("Archive is empty".to_string());
    }
    if cd_size == 0 {
        return Err(anyhow!("Invalid ZIP: empty central directory with entries"));
    }
    let cd_offset_u64 = cd_offset as u64;
    let cd_size_u64 = cd_size as u64;
    let cd_end = cd_offset_u64
        .checked_add(cd_size_u64)
        .ok_or_else(|| anyhow!("Invalid ZIP: central directory offset overflow"))?;
    if cd_end > size {
        return Err(anyhow!(
            "Invalid ZIP: central directory is out of file range"
        ));
    }

    let mut reader = ZipCdReader::new(backend, path, cd_offset_u64, cd_end, cancel);
    let mut out = String::new();
    let mut entries = 0usize;
    let mut truncated = false;

    while reader.pos < cd_end {
        if entries >= ZIP_MAX_ENTRIES {
            truncated = true;
            break;
        }
        let Some(header) = reader.read_vec(46).await? else {
            truncated = true;
            break;
        };
        if &header[..4] != b"PK\x01\x02" {
            return Err(anyhow!("Invalid ZIP central directory header"));
        }
        let name_len = u16::from_le_bytes(header[28..30].try_into()?) as usize;
        let extra_len = u16::from_le_bytes(header[30..32].try_into()?) as u64;
        let comment_len = u16::from_le_bytes(header[32..34].try_into()?) as u64;
        let Some(name_bytes) = reader.read_vec(name_len).await? else {
            truncated = true;
            break;
        };
        if out.len().saturating_add(name_bytes.len()).saturating_add(1) > ZIP_OUTPUT_BUDGET {
            truncated = true;
            break;
        }
        let skip = extra_len
            .checked_add(comment_len)
            .ok_or_else(|| anyhow!("Invalid ZIP central directory entry length"))?;
        reader.skip(skip).await?;
        let file_name = String::from_utf8_lossy(&name_bytes);
        out.push_str(&file_name);
        out.push('\n');
        entries += 1;
    }

    if truncated {
        out.push_str("... (truncated)\n");
    }
    if out.is_empty() {
        Ok("Archive is empty".to_string())
    } else {
        Ok(out)
    }
}

fn push_archive_entry(out: &mut String, entries: &mut usize, name: &str) -> bool {
    if *entries >= ARCHIVE_MAX_ENTRIES
        || out.len().saturating_add(name.len()).saturating_add(1) > ARCHIVE_OUTPUT_BUDGET
    {
        return false;
    }
    out.push_str(name);
    out.push('\n');
    *entries += 1;
    true
}

async fn list_tar_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
    cancel: &CancellationToken,
) -> Result<String> {
    if cancel.is_cancelled() {
        anyhow::bail!("Archive preview cancelled");
    }
    let read_len = size.min(TAR_COMPRESSED_READ_LIMIT);
    let data = backend.read_range(path, 0, read_len).await?;
    let input_truncated = size > data.len() as u64;
    let mut archive = tar::Archive::new(&data[..]);
    let mut out = String::new();
    let mut entries = 0usize;
    let mut truncated = false;

    match archive.entries() {
        Ok(iter) => {
            for entry in iter {
                if cancel.is_cancelled() {
                    anyhow::bail!("Archive preview cancelled");
                }
                match entry {
                    Ok(entry) => {
                        let entry_path = match entry.path() {
                            Ok(p) => p.display().to_string(),
                            Err(error) => {
                                if input_truncated {
                                    truncated = true;
                                    break;
                                }
                                return Err(anyhow!("Invalid TAR entry: {}", error));
                            }
                        };
                        if !push_archive_entry(&mut out, &mut entries, &entry_path) {
                            truncated = true;
                            break;
                        }
                    }
                    Err(error) => {
                        if input_truncated {
                            truncated = true;
                            break;
                        }
                        return Err(anyhow!("Invalid TAR archive: {}", error));
                    }
                }
            }
        }
        Err(error) => {
            if input_truncated {
                truncated = true;
            } else {
                return Err(anyhow!("Invalid TAR archive: {}", error));
            }
        }
    }

    if truncated {
        out.push_str("... (truncated)\n");
    }
    if out.is_empty() {
        if truncated {
            Ok("... (truncated)\n".to_string())
        } else {
            Ok("Archive is empty".to_string())
        }
    } else {
        Ok(out)
    }
}

async fn list_compressed_tar_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
    cancel: &CancellationToken,
    format: ArchiveFormat,
) -> Result<String> {
    if cancel.is_cancelled() {
        anyhow::bail!("Archive preview cancelled");
    }
    let read_len = size.min(TAR_COMPRESSED_READ_LIMIT);
    let data = backend.read_range(path, 0, read_len).await?;
    let compressed_truncated = size > data.len() as u64;
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        decode_compressed_tar(&data, compressed_truncated, &cancel, format)
    })
    .await?
}

fn decode_compressed_tar(
    data: &[u8],
    compressed_truncated: bool,
    cancel: &CancellationToken,
    format: ArchiveFormat,
) -> Result<String> {
    let (decoder, label): (Box<dyn Read>, &str) = match format {
        ArchiveFormat::Gzip => (Box::new(flate2::read::GzDecoder::new(data)), ".tar.gz"),
        ArchiveFormat::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::new(data)?;
            decoder.window_log_max(ZSTD_WINDOW_LOG_MAX)?;
            (Box::new(decoder), ".tar.zst")
        }
        ArchiveFormat::Xz => (
            Box::new(lzma_rust2::XzReader::new_mem_limit(
                data,
                true,
                XZ_MEMORY_LIMIT_KIB,
            )),
            ".tar.xz",
        ),
        ArchiveFormat::Bzip2 => (Box::new(bzip2::read::MultiBzDecoder::new(data)), ".tar.bz2"),
        _ => return Err(anyhow!("Unsupported compressed TAR format")),
    };
    let mut decoder = decoder.take(TAR_DECOMPRESSED_LIMIT as u64 + 1);
    let mut decompressed = Vec::new();
    let mut read_error = None;
    let mut decompressed_truncated = false;
    let mut buffer = [0u8; 16 * 1024];

    loop {
        if cancel.is_cancelled() {
            anyhow::bail!("Archive preview cancelled");
        }
        match decoder.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                if decompressed.len().saturating_add(n) > TAR_DECOMPRESSED_LIMIT {
                    let remaining = TAR_DECOMPRESSED_LIMIT.saturating_sub(decompressed.len());
                    decompressed.extend_from_slice(&buffer[..remaining]);
                    decompressed_truncated = true;
                    break;
                }
                decompressed.extend_from_slice(&buffer[..n]);
            }
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
    }

    let input_truncated = compressed_truncated || decompressed_truncated;
    if let Some(error) = read_error {
        if !input_truncated {
            return Err(anyhow!("Failed to decompress {}: {}", label, error));
        }
    }
    if decompressed.is_empty() {
        return Err(anyhow!(
            "Failed to decompress {} (data might be invalid or truncated)",
            label
        ));
    }

    let mut archive = tar::Archive::new(&decompressed[..]);
    let mut out = String::new();
    let mut entries = 0usize;
    let mut truncated = input_truncated;

    match archive.entries() {
        Ok(iter) => {
            for entry in iter {
                if cancel.is_cancelled() {
                    anyhow::bail!("Archive preview cancelled");
                }
                match entry {
                    Ok(entry) => {
                        let entry_path = match entry.path() {
                            Ok(p) => p.display().to_string(),
                            Err(error) => {
                                if truncated {
                                    break;
                                }
                                return Err(anyhow!("Invalid TAR entry in {}: {}", label, error));
                            }
                        };
                        if !push_archive_entry(&mut out, &mut entries, &entry_path) {
                            truncated = true;
                            break;
                        }
                    }
                    Err(error) => {
                        if truncated {
                            break;
                        }
                        return Err(anyhow!("Invalid TAR archive in {}: {}", label, error));
                    }
                }
            }
        }
        Err(error) => {
            if !truncated {
                return Err(anyhow!("Invalid TAR archive in {}: {}", label, error));
            }
        }
    }

    if truncated {
        out.push_str("... (truncated)\n");
    }
    if out.is_empty() {
        if truncated {
            Ok("... (truncated)\n".to_string())
        } else {
            Ok("Archive is empty".to_string())
        }
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_list_zip() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("test.zip");

        // Create a real zip file
        let file = File::create(&zip_path)?;
        let mut zip = zip::ZipWriter::new(file);

        zip.start_file("hello.txt", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"hello world")?;
        zip.start_file("folder/file.rs", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"fn main() {}")?;
        zip.finish()?;

        let backend = LocalBackend;
        let size = std::fs::metadata(&zip_path)?.len();
        let contents = list_archive_contents(&backend, &zip_path, size).await?;

        assert!(contents.contains("hello.txt"));
        assert!(contents.contains("folder/file.rs"));
        Ok(())
    }

    #[tokio::test]
    async fn test_list_tar() -> Result<()> {
        let dir = tempdir()?;
        let tar_path = dir.path().join("test.tar");

        let file = File::create(&tar_path)?;
        let mut tar = tar::Builder::new(file);

        let mut header = tar::Header::new_gnu();
        header.set_path("test.txt")?;
        header.set_size(5);
        header.set_cksum();
        tar.append(&header, b"hello".as_slice())?;
        tar.finish()?;

        let backend = LocalBackend;
        let size = std::fs::metadata(&tar_path)?.len();
        let contents = list_archive_contents(&backend, &tar_path, size).await?;

        assert!(contents.contains("test.txt"));
        Ok(())
    }

    fn make_zip(path: &std::path::Path, names: &[&str]) -> Result<()> {
        let file = File::create(path)?;
        let mut zip = zip::ZipWriter::new(file);
        for name in names {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(b"x")?;
        }
        zip.finish()?;
        Ok(())
    }

    struct CountingBackend<'a> {
        inner: &'a LocalBackend,
        requests: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    }

    #[async_trait::async_trait]
    impl StorageBackend for CountingBackend<'_> {
        async fn list_directory(&self, path: &PathBuf) -> Result<Vec<crate::core::FileMetadata>> {
            self.inner.list_directory(path).await
        }
        async fn get_metadata(&self, path: &PathBuf) -> Result<crate::core::FileMetadata> {
            self.inner.get_metadata(path).await
        }
        async fn calculate_hash(&self, path: &PathBuf) -> Result<String> {
            self.inner.calculate_hash(path).await
        }
        async fn read_file(&self, path: &PathBuf) -> Result<Vec<u8>> {
            self.inner.read_file(path).await
        }
        async fn read_range(&self, path: &PathBuf, offset: u64, length: u64) -> Result<Vec<u8>> {
            self.requests.lock().unwrap().push(length);
            self.inner.read_range(path, offset, length).await
        }
        async fn write_file(&self, path: &PathBuf, data: &[u8]) -> Result<()> {
            self.inner.write_file(path, data).await
        }
        async fn delete_file(&self, path: &PathBuf) -> Result<()> {
            self.inner.delete_file(path).await
        }
    }

    #[tokio::test]
    async fn test_zip_range_and_zip64_validation() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("bad.zip");
        make_zip(&zip_path, &["a.txt"])?;
        let original = std::fs::read(&zip_path)?;
        let eocd = original.len() - ZIP_EOCD_SIZE;

        // Declared central directory size extends far past EOF.
        let mut out_of_range = original.clone();
        out_of_range[eocd + 12..eocd + 16].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        std::fs::write(&zip_path, &out_of_range)?;
        let size = std::fs::metadata(&zip_path)?.len();
        let err = list_zip_contents(&LocalBackend, &zip_path, size, &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("out of file range"), "unexpected: {}", err);

        // ZIP64 sentinel is rejected instead of allocating/reading huge ranges.
        let mut zip64 = original;
        zip64[eocd + 12..eocd + 16].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        std::fs::write(&zip_path, &zip64)?;
        let size = std::fs::metadata(&zip_path)?.len();
        let err = list_zip_contents(&LocalBackend, &zip_path, size, &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ZIP64"), "unexpected: {}", err);
        Ok(())
    }

    #[tokio::test]
    async fn test_zip_many_entries_truncated() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("many.zip");
        let names: Vec<String> = (0..(ZIP_MAX_ENTRIES + 5))
            .map(|i| format!("file_{:04}.txt", i))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        make_zip(&zip_path, &refs)?;
        let size = std::fs::metadata(&zip_path)?.len();
        let contents = list_archive_contents(&LocalBackend, &zip_path, size).await?;
        assert!(contents.contains("... (truncated)"));
        let file_lines = contents
            .lines()
            .filter(|line| line.starts_with("file_"))
            .count();
        assert_eq!(file_lines, ZIP_MAX_ENTRIES);
        Ok(())
    }

    #[tokio::test]
    async fn test_zip_reads_are_bounded() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("bounded.zip");
        make_zip(&zip_path, &["a.txt", "b.txt", "nested/c.txt"])?;
        let size = std::fs::metadata(&zip_path)?.len();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend = CountingBackend {
            inner: &LocalBackend,
            requests: requests.clone(),
        };
        let contents = list_archive_contents(&backend, &zip_path, size).await?;
        assert!(contents.contains("a.txt"));
        assert!(contents.contains("nested/c.txt"));
        let requests = requests.lock().unwrap();
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|length| *length <= ZIP_TAIL_READ_LIMIT));
        Ok(())
    }

    #[tokio::test]
    async fn test_zip_cancellation() -> Result<()> {
        let dir = tempdir()?;
        let zip_path = dir.path().join("cancel.zip");
        make_zip(&zip_path, &["a.txt"])?;
        let size = std::fs::metadata(&zip_path)?.len();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = list_zip_contents(&LocalBackend, &zip_path, size, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cancelled"));
        Ok(())
    }

    #[tokio::test]
    async fn test_tar_gz_limits_and_invalid_data() -> Result<()> {
        let dir = tempdir()?;
        let tar_gz_path = dir.path().join("bomb.tar.gz");
        {
            let file = File::create(&tar_gz_path)?;
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_path("big.bin")?;
            header.set_size(4 * 1024 * 1024);
            header.set_cksum();
            let data = vec![0u8; 4 * 1024 * 1024];
            builder.append(&header, data.as_slice())?;
            builder.finish()?;
        }
        let valid_size = std::fs::metadata(&tar_gz_path)?.len();
        assert!(valid_size < TAR_COMPRESSED_READ_LIMIT);
        let list = list_archive_contents(&LocalBackend, &tar_gz_path, valid_size).await?;
        assert!(list.contains("big.bin"), "list was: {}", list);
        assert!(list.contains("... (truncated)"));

        let invalid_path = dir.path().join("invalid.tar.gz");
        std::fs::write(&invalid_path, b"not a gzip stream")?;
        let size = std::fs::metadata(&invalid_path)?.len();
        let result = list_archive_contents(&LocalBackend, &invalid_path, size).await;
        assert!(result.is_err());
        Ok(())
    }

    fn tar_bytes(content: &[u8]) -> Result<Vec<u8>> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path("first file.txt")?;
        header.set_size(content.len() as u64);
        header.set_cksum();
        builder.append(&header, content)?;
        builder.finish()?;
        Ok(builder.into_inner()?)
    }

    fn compress_tar(format: ArchiveFormat, data: &[u8]) -> Result<Vec<u8>> {
        match format {
            ArchiveFormat::Zstd => Ok(zstd::stream::encode_all(data, 0)?),
            ArchiveFormat::Bzip2 => {
                let mut encoder =
                    bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
                encoder.write_all(data)?;
                Ok(encoder.finish()?)
            }
            ArchiveFormat::Xz => {
                let mut encoder =
                    lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(6))?;
                encoder.write_all(data)?;
                Ok(encoder.finish()?)
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn test_compressed_tar_formats_and_limits() -> Result<()> {
        let dir = tempdir()?;
        let contents = tar_bytes(&vec![0; 2 * TAR_DECOMPRESSED_LIMIT])?;
        let cases = [
            (
                ArchiveFormat::Zstd,
                ["file.tar.zst", "file.tzst", "file.TAR.ZST"],
            ),
            (
                ArchiveFormat::Xz,
                ["file.tar.xz", "file.txz", "file.TAR.XZ"],
            ),
            (
                ArchiveFormat::Bzip2,
                ["file.tar.bz2", "file.tbz", "file.TBZ2"],
            ),
        ];
        for (format, names) in cases {
            let compressed = compress_tar(format, &contents)?;
            for name in names {
                let path = dir.path().join(name);
                std::fs::write(&path, &compressed)?;
                assert!(is_archive_preview(&path));
                let result =
                    list_archive_contents(&LocalBackend, &path, compressed.len() as u64).await?;
                assert!(result.contains("first file.txt"), "{name}: {result}");
                assert!(result.contains("... (truncated)"), "{name}: {result}");
            }
            let small = compress_tar(format, &tar_bytes(b"hello")?)?;
            let path = dir.path().join(names[0]);
            std::fs::write(&path, &small)?;
            assert_eq!(
                list_archive_contents(&LocalBackend, &path, small.len() as u64).await?,
                "first file.txt\n"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_compressed_tar_invalid_empty_and_cancellation() -> Result<()> {
        let dir = tempdir()?;
        let mut empty = tar::Builder::new(Vec::new());
        empty.finish()?;
        let empty = empty.into_inner()?;
        for (format, name) in [
            (ArchiveFormat::Zstd, "test.tar.zst"),
            (ArchiveFormat::Xz, "test.tar.xz"),
            (ArchiveFormat::Bzip2, "test.tar.bz2"),
        ] {
            let path = dir.path().join(name);
            let data = compress_tar(format, &empty)?;
            std::fs::write(&path, &data)?;
            assert_eq!(
                list_archive_contents(&LocalBackend, &path, data.len() as u64).await?,
                "Archive is empty"
            );
            std::fs::write(&path, &data[..data.len() - 4])?;
            assert!(
                list_archive_contents(&LocalBackend, &path, (data.len() - 4) as u64)
                    .await
                    .is_err(),
                "{name}: truncated stream must fail"
            );
            let cancel = CancellationToken::new();
            cancel.cancel();
            assert!(list_archive_contents_cancellable(
                &LocalBackend,
                &path,
                data.len() as u64,
                &cancel
            )
            .await
            .is_err());
            std::fs::write(&path, b"not compressed data")?;
            assert!(list_archive_contents(&LocalBackend, &path, 19)
                .await
                .is_err());
        }
        assert!(is_archive_preview(Path::new("other.gz")));
        assert!(!is_archive_preview(Path::new("other.xz")));
        assert!(!is_archive_preview(Path::new("other.zst")));
        assert!(!is_archive_preview(Path::new("other.bz2")));
        Ok(())
    }

    #[tokio::test]
    async fn test_compressed_tar_concatenated_streams() -> Result<()> {
        let dir = tempdir()?;
        let tar = tar_bytes(b"hello")?;
        for (format, name) in [
            (ArchiveFormat::Zstd, "test.tar.zst"),
            (ArchiveFormat::Xz, "test.tar.xz"),
            (ArchiveFormat::Bzip2, "test.tar.bz2"),
        ] {
            let mut data = compress_tar(format, &tar[..256])?;
            data.extend(compress_tar(format, &tar[256..])?);
            let path = dir.path().join(name);
            std::fs::write(&path, &data)?;
            assert_eq!(
                list_archive_contents(&LocalBackend, &path, data.len() as u64).await?,
                "first file.txt\n",
                "{name}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_compressed_tar_input_limit() -> Result<()> {
        let dir = tempdir()?;
        let mut seed = 0x1234_5678u32;
        let data: Vec<u8> = (0..TAR_DECOMPRESSED_LIMIT + 200_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let tar = tar_bytes(&data)?;
        for (format, name) in [
            (ArchiveFormat::Zstd, "test.tar.zst"),
            (ArchiveFormat::Xz, "test.tar.xz"),
            (ArchiveFormat::Bzip2, "test.tar.bz2"),
        ] {
            let path = dir.path().join(name);
            let compressed = compress_tar(format, &tar)?;
            assert!(
                compressed.len() as u64 > TAR_COMPRESSED_READ_LIMIT,
                "{name}"
            );
            std::fs::write(&path, &compressed)?;
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let backend = CountingBackend {
                inner: &LocalBackend,
                requests: requests.clone(),
            };
            let result = list_archive_contents(&backend, &path, compressed.len() as u64).await?;
            assert!(result.contains("first file.txt"), "{name}: {result}");
            assert!(result.contains("... (truncated)"), "{name}: {result}");
            assert_eq!(*requests.lock().unwrap(), vec![TAR_COMPRESSED_READ_LIMIT]);
        }
        Ok(())
    }

    #[test]
    fn test_xz_rejects_oversized_dictionary() {
        let data = [
            0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x02, 0x00,
            0x21, 0x01, 0x1c, 0x00, 0x00, 0x00, 0x10, 0xcf, 0x58, 0xcc, 0x01, 0x00, 0x03, 0x74,
            0x65, 0x73, 0x74, 0x00, 0xa5, 0x75, 0x0c, 0xc1, 0xa7, 0xfd, 0x15, 0xfa, 0x00, 0x01,
            0x1c, 0x04, 0x6f, 0x2c, 0x9c, 0xc1, 0x1f, 0xb6, 0xf3, 0x7d, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x04, 0x59, 0x5a,
        ];
        let error =
            decode_compressed_tar(&data, false, &CancellationToken::new(), ArchiveFormat::Xz)
                .unwrap_err();
        assert!(error.to_string().contains("mem_limit"), "{error}");
    }

    #[test]
    fn test_zstd_rejects_oversized_window() {
        let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x80, 0x01, 0x00, 0x00];
        let error = decode_compressed_tar(
            &frame,
            false,
            &CancellationToken::new(),
            ArchiveFormat::Zstd,
        )
        .unwrap_err();
        assert!(error.to_string().contains("memory"), "{error}");
    }

    #[tokio::test]
    async fn test_tar_large_input_truncated() -> Result<()> {
        let dir = tempdir()?;
        let tar_path = dir.path().join("large.tar");
        {
            let file = File::create(&tar_path)?;
            let mut builder = tar::Builder::new(file);
            let mut header = tar::Header::new_gnu();
            header.set_path("large.bin")?;
            header.set_size(2 * 1024 * 1024);
            header.set_cksum();
            let data = vec![0u8; 2 * 1024 * 1024];
            builder.append(&header, data.as_slice())?;
            builder.finish()?;
        }
        let size = std::fs::metadata(&tar_path)?.len();
        assert!(size > TAR_COMPRESSED_READ_LIMIT);
        let contents = list_archive_contents(&LocalBackend, &tar_path, size).await?;
        assert!(contents.contains("large.bin"));
        assert!(contents.contains("... (truncated)"));
        Ok(())
    }
}
