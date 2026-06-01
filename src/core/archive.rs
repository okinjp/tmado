use std::path::PathBuf;
use anyhow::{Result, anyhow};
use crate::core::StorageBackend;
use std::io::Read;

pub async fn list_archive_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
) -> Result<String> {
    let ext = path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "zip" => list_zip_contents(backend, path, size).await,
        "tar" => list_tar_contents(backend, path, size).await,
        "gz" | "tgz" if path.to_string_lossy().ends_with(".tar.gz") || ext == "tgz" => {
            list_tar_gz_contents(backend, path, size).await
        }
        _ => Err(anyhow!("Unsupported archive format")),
    }
}

async fn list_zip_contents(
    backend: &dyn StorageBackend,
    path: &PathBuf,
    size: u64,
) -> Result<String> {
    // Read the end of the file to find EOCD
    let read_size = size.min(65536 + 22);
    let offset = size.saturating_sub(read_size);
    let data = backend.read_range(path, offset, read_size).await?;

    // Search for EOCD signature: 0x06054b50
    let mut eocd_pos = None;
    for i in (0..data.len().saturating_sub(4)).rev() {
        if &data[i..i+4] == b"\x50\x4b\x05\x06" {
            eocd_pos = Some(i);
            break;
        }
    }

    let eocd_pos = eocd_pos.ok_or_else(|| anyhow!("EOCD not found"))?;
    let eocd = &data[eocd_pos..];
    
    if eocd.len() < 22 {
        return Err(anyhow!("Invalid EOCD size"));
    }

    let cd_size = u32::from_le_bytes(eocd[12..16].try_into()?);
    let cd_offset = u32::from_le_bytes(eocd[16..20].try_into()?);

    // Read Central Directory
    let cd_data = backend.read_range(path, cd_offset as u64, cd_size as u64).await?;
    
    let mut out = String::new();
    let mut pos = 0;
    while pos + 46 <= cd_data.len() {
        if &cd_data[pos..pos+4] != b"\x50\x4b\x01\x02" {
            break;
        }
        let n = u16::from_le_bytes(cd_data[pos+28..pos+30].try_into()?) as usize;
        let m = u16::from_le_bytes(cd_data[pos+30..pos+32].try_into()?) as usize;
        let k = u16::from_le_bytes(cd_data[pos+32..pos+34].try_into()?) as usize;
        
        if pos + 46 + n > cd_data.len() { break; }
        
        let file_name = String::from_utf8_lossy(&cd_data[pos+46..pos+46+n]);
        out.push_str(&format!("{}\n", file_name));
        
        pos += 46 + n + m + k;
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
        let contents = list_zip_contents(&backend, &zip_path, size).await?;
        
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
}
