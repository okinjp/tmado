use crate::core::config::DuplicateConfig;
use crate::core::{FileMetadata, StorageBackend};
use anyhow::Result;
use async_trait::async_trait;
use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct PathFilter {
    include_hidden: bool,
    min_size: u64,
    max_size: u64,
    include_extensions: Option<HashSet<String>>,
    exclude_extensions: HashSet<String>,
    include_globs: Vec<Regex>,
    exclude_globs: Vec<Regex>,
}

fn normalize_extension(value: &str) -> String {
    value.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn glob_to_regex(pattern: &str) -> Result<Regex> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '*' => {
                if index + 1 < chars.len() && chars[index + 1] == '*' {
                    index += 1;
                    if index + 1 < chars.len() && chars[index + 1] == '/' {
                        index += 1;
                        out.push_str("(?:.*/)?");
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => out.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '[' => {
                // Copy a simple character class through to regex, handling
                // leading negation. An unterminated class is treated literally.
                let mut end = index + 1;
                while end < chars.len() && chars[end] != ']' {
                    end += 1;
                }
                if end >= chars.len() {
                    out.push_str("\\[");
                } else {
                    out.push('[');
                    let mut start = index + 1;
                    if start < end && (chars[start] == '!' || chars[start] == '^') {
                        out.push('^');
                        start += 1;
                    }
                    for &class_ch in &chars[start..end] {
                        if class_ch == '\\' {
                            out.push_str("\\\\");
                        } else {
                            out.push(class_ch);
                        }
                    }
                    out.push(']');
                    index = end;
                }
            }
            _ => out.push(ch),
        }
        index += 1;
    }
    out.push('$');
    Regex::new(&out).map_err(|error| anyhow::anyhow!("Invalid glob '{}': {}", pattern, error))
}

impl PathFilter {
    pub fn allow_all() -> Self {
        Self {
            include_hidden: true,
            min_size: 0,
            max_size: 0,
            include_extensions: None,
            exclude_extensions: HashSet::new(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        }
    }

    pub fn from_duplicate_config(config: &DuplicateConfig) -> Result<Self> {
        if config.max_size > 0 && config.min_size > config.max_size {
            anyhow::bail!(
                "duplicates.min_size ({}) must not exceed duplicates.max_size ({})",
                config.min_size,
                config.max_size
            );
        }
        let include_extensions: HashSet<String> = config
            .include_extensions
            .iter()
            .map(|ext| normalize_extension(ext))
            .filter(|ext| !ext.is_empty())
            .collect();
        let include_extensions = (!include_extensions.is_empty()).then_some(include_extensions);
        let exclude_extensions = config
            .exclude_extensions
            .iter()
            .map(|ext| normalize_extension(ext))
            .filter(|ext| !ext.is_empty())
            .collect();
        let include_globs = config
            .include_globs
            .iter()
            .filter(|pattern| !pattern.trim().is_empty())
            .map(|pattern| glob_to_regex(pattern.trim()))
            .collect::<Result<Vec<_>>>()?;
        let exclude_globs = config
            .exclude_globs
            .iter()
            .filter(|pattern| !pattern.trim().is_empty())
            .map(|pattern| glob_to_regex(pattern.trim()))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            include_hidden: config.include_hidden,
            min_size: config.min_size,
            max_size: config.max_size,
            include_extensions,
            exclude_extensions,
            include_globs,
            exclude_globs,
        })
    }

    fn normalize_rel(relative: &Path) -> String {
        relative
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string()
    }

    fn hidden_path(relative: &Path) -> bool {
        relative.components().any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|name| name.starts_with('.') && name != "." && name != "..")
        })
    }

    fn glob_matches(regex: &Regex, value: &str) -> bool {
        if regex.is_match(value) {
            return true;
        }
        // A relative pattern such as `node_modules/**` also applies when the
        // directory appears below the scan root.
        value
            .match_indices('/')
            .any(|(index, _)| regex.is_match(&value[index + 1..]))
    }

    fn excluded_by_glob(&self, value: &str) -> bool {
        self.exclude_globs
            .iter()
            .any(|regex| Self::glob_matches(regex, value))
    }

    fn matches_globs(&self, value: &str) -> bool {
        self.include_globs.is_empty()
            || self
                .include_globs
                .iter()
                .any(|regex| Self::glob_matches(regex, value))
    }

    pub fn allows_dir(&self, relative: &Path) -> bool {
        if !self.include_hidden && Self::hidden_path(relative) {
            return false;
        }
        let value = Self::normalize_rel(relative);
        if self.excluded_by_glob(&value) {
            return false;
        }
        if !value.ends_with('/') && self.excluded_by_glob(&format!("{}/", value)) {
            return false;
        }
        true
    }

    pub fn allows_file(&self, relative: &Path, meta: &FileMetadata) -> bool {
        if !self.include_hidden && Self::hidden_path(relative) {
            return false;
        }
        if meta.size < self.min_size {
            return false;
        }
        if self.max_size > 0 && meta.size > self.max_size {
            return false;
        }
        let extension = meta
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(normalize_extension);
        if let Some(include) = &self.include_extensions {
            if extension.as_ref().is_none_or(|ext| !include.contains(ext)) {
                return false;
            }
        }
        if let Some(ext) = &extension {
            if self.exclude_extensions.contains(ext) {
                return false;
            }
        }
        let value = Self::normalize_rel(relative);
        if self.excluded_by_glob(&value) {
            return false;
        }
        self.matches_globs(&value)
    }
}

#[async_trait]
pub trait FileVisitor: Send {
    async fn visit_file(&mut self, path: &PathBuf, meta: &FileMetadata) -> Result<()>;
}

/// Walk regular files under `root`, applying the shared path filter and
/// skipping symlink files/directories. Cancellation stops without discarding
/// results already delivered to the visitor.
pub async fn walk_files(
    backend: &dyn StorageBackend,
    root: &Path,
    filter: &PathFilter,
    cancel: &CancellationToken,
    visitor: &mut dyn FileVisitor,
) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let entries = backend.list_directory(&current).await?;
        for entry in entries {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let relative = entry
                .path
                .strip_prefix(root)
                .unwrap_or(entry.path.as_path())
                .to_path_buf();
            if entry.is_dir {
                if !entry.is_symlink && filter.allows_dir(&relative) {
                    stack.push(entry.path);
                }
            } else if !entry.is_symlink && filter.allows_file(&relative, &entry) {
                visitor.visit_file(&entry.path, &entry).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(path: &str, size: u64) -> FileMetadata {
        FileMetadata {
            path: PathBuf::from(path),
            display_name: None,
            size,
            is_dir: false,
            is_symlink: false,
            modified: None,
            hash: None,
        }
    }

    fn config() -> DuplicateConfig {
        DuplicateConfig::default()
    }

    #[test]
    fn default_filter_excludes_hidden_and_empty_files() -> Result<()> {
        let filter = PathFilter::from_duplicate_config(&config())?;
        assert!(!filter.allows_file(Path::new(".secret"), &metadata(".secret", 10)));
        assert!(!filter.allows_file(Path::new("dir/.cache/a"), &metadata("dir/.cache/a", 10)));
        assert!(!filter.allows_file(Path::new("empty.txt"), &metadata("empty.txt", 0)));
        assert!(filter.allows_file(Path::new("a.txt"), &metadata("a.txt", 1)));
        assert!(!filter.allows_dir(Path::new(".git")));
        assert!(!filter.allows_dir(Path::new("sub/.hidden")));
        Ok(())
    }

    #[test]
    fn filter_extensions_and_globs() -> Result<()> {
        let mut config = config();
        config.include_extensions = vec!["JPG".into(), ".png".into()];
        config.exclude_extensions = vec!["png".into()];
        config.exclude_globs = vec!["node_modules/**".into(), "*.tmp".into()];
        let filter = PathFilter::from_duplicate_config(&config)?;
        assert!(filter.allows_file(Path::new("a.jpg"), &metadata("a.jpg", 10)));
        assert!(!filter.allows_file(Path::new("a.png"), &metadata("a.png", 10)));
        assert!(!filter.allows_file(Path::new("a.txt"), &metadata("a.txt", 10)));
        assert!(!filter.allows_dir(Path::new("node_modules")));
        assert!(!filter.allows_file(
            Path::new("dir/node_modules/a.jpg"),
            &metadata("dir/node_modules/a.jpg", 10)
        ));
        assert!(!filter.allows_file(Path::new("a.tmp"), &metadata("a.tmp", 10)));
        Ok(())
    }

    #[test]
    fn filter_min_max_size_and_include_glob() -> Result<()> {
        let mut config = config();
        config.min_size = 5;
        config.max_size = 10;
        config.include_globs = vec!["**/*.rs".into()];
        let filter = PathFilter::from_duplicate_config(&config)?;
        assert!(!filter.allows_file(Path::new("a.rs"), &metadata("a.rs", 4)));
        assert!(filter.allows_file(Path::new("a.rs"), &metadata("a.rs", 5)));
        assert!(!filter.allows_file(Path::new("a.rs"), &metadata("a.rs", 11)));
        assert!(filter.allows_file(Path::new("src/lib.rs"), &metadata("src/lib.rs", 7)));
        assert!(!filter.allows_file(Path::new("src/lib.txt"), &metadata("src/lib.txt", 7)));
        Ok(())
    }
}
