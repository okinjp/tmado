use std::path::PathBuf;
use anyhow::{Result, anyhow};
use crate::core::StorageBackend;
use std::io::Read;
use tokio_util::sync::CancellationToken;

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
    let ext = path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "zip" => list_zip_contents(backend, path, size, cancel).await,
        "tar" => list_tar_contents(backend, path, size).await,
        "gz" | "tgz" if path.to_string_lossy().ends_with(".tar.gz") || ext == "tgz" => {
            list_tar_gz_contents(backend, path, size).await
        }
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
            let comment_len =
                u16::from_le_bytes(data[i + 20..i + 22].try_into()?) as usize;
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
        return Err(anyhow!("Invalid ZIP: central directory is out of file range"));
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
        if out
            .len()
            .saturating_add(name_bytes.len())
            .saturating_add(1)
            > ZIP_OUTPUT_BUDGET
        {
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

async fn list_tar_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    _size: u64,
) -> Result<String> {
    // Read first 1MB for preview
    let data = backend.read_range(path, 0, 1024 * 1024).await?;
    let mut archive = tar::Archive::new(&data[..]);
    let mut out = String::new();
    
    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path()?;
        out.push_str(&format!("{}\n", path.display()));
        if out.lines().count() > 1000 {
            out.push_str("... (truncated)\n");
            break;
        }
    }
    
    Ok(out)
}

async fn list_tar_gz_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    _size: u64,
) -> Result<String> {
    // For tar.gz, we need to decompress.
    // Reading 1MB of compressed data might be enough for a good preview.
    let data = backend.read_range(path, 0, 1024 * 1024).await?;
    let mut decoder = flate2::read::GzDecoder::new(&data[..]);
    
    // We can't use tar::Archive::entries directly on a partial GzDecoder because it might end mid-block.
    // But we can try to read as much as possible.
    let mut decompressed = Vec::new();
    let _ = decoder.read_to_end(&mut decompressed);
    
    if decompressed.is_empty() {
        return Ok("Failed to decompress .tar.gz (data might be invalid)".to_string());
    }
    
    let mut archive = tar::Archive::new(&decompressed[..]);
    let mut out = String::new();
    
    match archive.entries() {
        Ok(entries) => {
            for entry in entries {
                if let Ok(entry) = entry {
                    if let Ok(path) = entry.path() {
                        out.push_str(&format!("{}\n", path.display()));
                    }
                } else {
                    break;
                }
                if out.lines().count() > 1000 {
                    out.push_str("... (truncated)\n");
                    break;
                }
            }
        }
        Err(_) => {
            out.push_str("Failed to parse TAR inside GZ (partial data)\n");
        }
    }
    
    if out.is_empty() {
        Ok("Failed to preview .tar.gz (data might be too large or invalid)".to_string())
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local::LocalBackend;
    use tempfile::tempdir;
    use std::fs::File;
    use std::io::Write;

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
        let contents = list_tar_contents(&backend, &tar_path, size).await?;
        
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
        assert!(requests
            .iter()
            .all(|length| *length <= ZIP_TAIL_READ_LIMIT));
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

}
