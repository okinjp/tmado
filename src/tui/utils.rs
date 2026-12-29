pub fn format_size(size: u64) -> String {
    if size < 1024 {
        format!("{} B", size)
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else if size < 1024 * 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", size as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Return the longest common parent directory prefix of `paths`.
/// Root-only, empty, and single-dot prefixes are treated as not useful.
pub fn common_parent_prefix(paths: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let first = paths.first()?;
    let mut prefix = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())?
        .to_path_buf();
    for path in paths.iter().skip(1) {
        while !path.starts_with(&prefix) {
            prefix = match prefix.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => return None,
            };
        }
    }
    if prefix == std::path::Path::new("/") || prefix == std::path::Path::new(".") {
        return None;
    }
    Some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn common_parent_prefix_finds_common_ancestor() {
        assert_eq!(
            common_parent_prefix(&[PathBuf::from("/a/b/x.txt"), PathBuf::from("/a/b/sub/y.txt"),]),
            Some(PathBuf::from("/a/b"))
        );
        assert_eq!(
            common_parent_prefix(&[PathBuf::from("/a/b/x.txt"), PathBuf::from("/a/c/y.txt")]),
            Some(PathBuf::from("/a"))
        );
        assert_eq!(
            common_parent_prefix(&[PathBuf::from("/a/x.txt"), PathBuf::from("/b/y.txt")]),
            None
        );
        assert_eq!(common_parent_prefix(&[PathBuf::from("x.txt")]), None);
        assert_eq!(common_parent_prefix(&[]), None);
    }
}
