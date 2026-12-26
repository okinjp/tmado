use crate::core::FileMetadata;
use std::path::{Path, PathBuf};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub async fn bounded_completion<F>(
    request: &tokio_util::sync::CancellationToken,
    work_cancel: &tokio_util::sync::CancellationToken,
    timeout: std::time::Duration,
    work: F,
) -> Option<Result<Vec<PathSuggestion>, String>>
where
    F: std::future::Future<Output = Result<Vec<PathSuggestion>, String>>,
{
    tokio::select! {
        _ = request.cancelled() => None,
        result = tokio::time::timeout(timeout, work) => Some(match result {
            Ok(result) => result,
            Err(_) => {
                work_cancel.cancel();
                Err("Completion timed out".to_string())
            }
        }),
    }
}

pub const MAX_PATH_SUGGESTIONS: usize = 100;
pub const MAX_RECENT_PATHS: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathSuggestion {
    pub value: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathQuery {
    pub actual_dir: PathBuf,
    pub partial: String,
    pub display_prefix: String,
}

/// Parse a tab URI without letting its suffix escape the tab's directory.
pub fn parse_tab_path(input: &str) -> Result<(u64, &str), &'static str> {
    let rest = input.strip_prefix("tab://").ok_or("Not a tab URI")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let id = if let Some((id, label)) = authority.split_once('[') {
        if !label.ends_with(']') || label[..label.len() - 1].contains(['[', ']']) {
            return Err("Invalid tab label");
        }
        id
    } else {
        authority
    };
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err("Invalid tab ID");
    }
    let id = id.parse().map_err(|_| "Invalid tab ID")?;
    if path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|part| part == "." || part == "..")
        || path.contains("://")
        || path.chars().any(char::is_control)
    {
        return Err("Invalid tab path");
    }
    Ok((id, path))
}

pub fn tab_label(id: u64, label: &str) -> String {
    let label: String = label
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '[' | ']') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    format!("tab://{}[{}]/", id, label)
}

/// Split the typed path into the directory to list, the partial final
/// component, and the display prefix used to format suggestions.
pub fn build_path_query(input: &str, current_dir: &Path, home: Option<&Path>) -> Option<PathQuery> {
    if input.is_empty() || input.contains("://") {
        return None;
    }
    let normalized = if input == "~" { "~/" } else { input };
    let (display_prefix, partial) = if normalized.ends_with('/') {
        (normalized.to_string(), String::new())
    } else if let Some(index) = normalized.rfind('/') {
        (
            normalized[..=index].to_string(),
            normalized[index + 1..].to_string(),
        )
    } else {
        (String::new(), normalized.to_string())
    };
    let actual_dir = if display_prefix.is_empty() {
        current_dir.to_path_buf()
    } else if display_prefix == "~/" {
        home?.to_path_buf()
    } else if let Some(rest) = display_prefix.strip_prefix("~/") {
        home?.join(rest)
    } else if display_prefix.starts_with('/') {
        PathBuf::from(&display_prefix)
    } else {
        current_dir.join(&display_prefix)
    };
    Some(PathQuery {
        actual_dir,
        partial,
        display_prefix,
    })
}

fn sort_and_cap_suggestions(suggestions: &mut Vec<PathSuggestion>) {
    suggestions.sort_by(|a, b| {
        (!a.is_dir, a.value.to_lowercase())
            .cmp(&(!b.is_dir, b.value.to_lowercase()))
            .then_with(|| a.value.cmp(&b.value))
    });
    suggestions.dedup_by(|a, b| a.value == b.value);
    suggestions.truncate(MAX_PATH_SUGGESTIONS);
}

fn path_value(prefix: &str, name: &str, is_dir: bool) -> String {
    if is_dir {
        format!("{}{}/", prefix, name)
    } else {
        format!("{}{}", prefix, name)
    }
}

fn matches_partial(name: &str, partial: &str) -> bool {
    if name.starts_with('.') && !partial.starts_with('.') {
        return false;
    }
    name.starts_with(partial)
}

pub fn local_path_suggestions(query: &PathQuery) -> Result<Vec<PathSuggestion>, String> {
    let read_dir = match std::fs::read_dir(&query.actual_dir) {
        Ok(read_dir) => read_dir,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(format!("{}: {}", query.actual_dir.display(), error));
        }
    };
    let mut suggestions = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !matches_partial(&name, &query.partial) {
            continue;
        }
        let is_dir = entry.path().is_dir();
        suggestions.push(PathSuggestion {
            value: path_value(&query.display_prefix, &name, is_dir),
            is_dir,
        });
    }
    sort_and_cap_suggestions(&mut suggestions);
    Ok(suggestions)
}

pub fn backend_path_suggestions(
    query: &PathQuery,
    entries: &[FileMetadata],
) -> Vec<PathSuggestion> {
    let mut suggestions = Vec::new();
    for entry in entries {
        let Some(name) = entry.path.file_name().map(|name| name.to_string_lossy()) else {
            continue;
        };
        let name = name.to_string();
        if name.is_empty() || !matches_partial(&name, &query.partial) {
            continue;
        }
        suggestions.push(PathSuggestion {
            value: path_value(&query.display_prefix, &name, entry.is_dir),
            is_dir: entry.is_dir,
        });
    }
    sort_and_cap_suggestions(&mut suggestions);
    suggestions
}

pub fn recent_path_suggestions(recent_paths: &[String]) -> Vec<PathSuggestion> {
    let mut seen = std::collections::HashSet::new();
    let mut suggestions = Vec::new();
    for path in recent_paths {
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        suggestions.push(PathSuggestion {
            value: path.clone(),
            is_dir: true,
        });
        if suggestions.len() >= MAX_RECENT_PATHS {
            break;
        }
    }
    suggestions
}

pub fn record_recent_path(recent_paths: &mut Vec<String>, path: String) {
    if path.is_empty() {
        return;
    }
    recent_paths.retain(|existing| existing != &path);
    recent_paths.insert(0, path);
    recent_paths.truncate(MAX_RECENT_PATHS);
}

/// Suggest `ssh://<host>` entries from OpenSSH config when the user types an
/// ssh URI. Paths after the host are left for the SSH session to resolve.
pub fn ssh_host_suggestions(input: &str, config_text: Option<&str>) -> Vec<PathSuggestion> {
    if !input.starts_with("ssh://") {
        return Vec::new();
    }
    let rest = &input["ssh://".len()..];
    if rest.contains('/') {
        return Vec::new();
    }
    let Some(config_text) = config_text else {
        return Vec::new();
    };
    let mut hosts = Vec::new();
    for line in config_text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for token in parts {
            if token.starts_with('#') {
                break;
            }
            if token.contains(['*', '?', '!']) {
                continue;
            }
            hosts.push(token.to_string());
        }
    }
    hosts.sort();
    hosts.dedup();
    let mut suggestions = Vec::new();
    for host in hosts {
        let value = format!("ssh://{}", host);
        if value.starts_with(input) {
            suggestions.push(PathSuggestion {
                value,
                is_dir: true,
            });
        }
    }
    suggestions.truncate(MAX_PATH_SUGGESTIONS);
    suggestions
}

pub fn clamp_char_boundary(text: &str, mut index: usize) -> usize {
    if index > text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

pub fn prev_char_boundary(text: &str, index: usize) -> usize {
    let mut index = clamp_char_boundary(text, index);
    if index == 0 {
        return 0;
    }
    index -= 1;
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

pub fn next_char_boundary(text: &str, index: usize) -> usize {
    let mut index = clamp_char_boundary(text, index);
    if index >= text.len() {
        return text.len();
    }
    index += 1;
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Return `(before_cursor, cursor_glyph, after_cursor)` for rendering a
/// single-line path input with a visible cursor inside `max_width` columns.
pub fn input_cursor_layout(
    text: &str,
    cursor: usize,
    max_width: usize,
) -> (String, String, String) {
    if max_width == 0 {
        return (String::new(), String::new(), String::new());
    }
    let cursor = clamp_char_boundary(text, cursor);
    let chars: Vec<char> = text.chars().collect();
    let cursor_idx = text[..cursor].chars().count();
    let cursor_char = chars.get(cursor_idx).copied();
    let cursor_width = cursor_char
        .and_then(|ch| ch.width())
        .unwrap_or(1)
        .max(1)
        .min(max_width);
    let before_budget = max_width.saturating_sub(cursor_width);
    let mut start_idx = cursor_idx;
    let mut used = 0usize;
    while start_idx > 0 {
        let ch = chars[start_idx - 1];
        let width = ch.width().unwrap_or(0);
        if used + width > before_budget {
            break;
        }
        used += width;
        start_idx -= 1;
    }
    let before: String = chars[start_idx..cursor_idx].iter().collect();
    let cursor_glyph = cursor_char
        .map(|ch| ch.to_string())
        .unwrap_or_else(|| " ".to_string());
    let mut after = String::new();
    if cursor_char.is_some() {
        let mut remaining = max_width.saturating_sub(used + cursor_width);
        for &ch in chars.iter().skip(cursor_idx + 1) {
            let width = ch.width().unwrap_or(0);
            if width > remaining {
                break;
            }
            after.push(ch);
            remaining -= width;
        }
    }
    (before, cursor_glyph, after)
}

pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = ch.width().unwrap_or(0);
        if used + width > max_width {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suggestion(value: &str, is_dir: bool) -> PathSuggestion {
        PathSuggestion {
            value: value.to_string(),
            is_dir,
        }
    }

    #[tokio::test]
    async fn completion_timeout_and_cancellation_drop_pending_work() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.child_token();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Guard(dropped.clone());
        let work = async move {
            let _guard = guard;
            std::future::pending::<Result<Vec<PathSuggestion>, String>>().await
        };
        let result =
            bounded_completion(&token, &child, std::time::Duration::from_millis(10), work).await;
        assert!(result.unwrap().unwrap_err().contains("timed out"));
        assert!(child.is_cancelled());
        assert!(dropped.load(Ordering::SeqCst));

        let token = tokio_util::sync::CancellationToken::new();
        let child = token.child_token();
        token.cancel();
        assert!(bounded_completion(
            &token,
            &child,
            std::time::Duration::from_secs(1),
            std::future::pending()
        )
        .await
        .is_none());
    }

    #[test]
    fn tab_uri_uses_stable_id_and_rejects_escaping_paths() {
        assert_eq!(
            parse_tab_path("tab://12[日本語]/folder/file"),
            Ok((12, "folder/file"))
        );
        assert_eq!(parse_tab_path("tab://12/folder"), Ok((12, "folder")));
        assert_eq!(parse_tab_path("tab://12"), Ok((12, "")));
        assert_eq!(tab_label(12, "日本語/a[b]"), "tab://12[日本語_a_b_]/");
        for value in [
            "tab://",
            "tab://abc/x",
            "tab://1[bad/x",
            "tab://1//absolute",
            "tab://1/../secret",
            "tab://1/./x",
            "tab://1/a\\b",
            "tab://1/ssh://host",
        ] {
            assert!(parse_tab_path(value).is_err(), "{value}");
        }
    }

    #[test]
    fn test_build_path_query_variants() {
        let current = Path::new("/work/dir");
        let home = Path::new("/home/me");
        let query = build_path_query("/tmp/", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/tmp"));
        assert_eq!(query.partial, "");
        assert_eq!(query.display_prefix, "/tmp/");

        let query = build_path_query("/tmp/fo", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/tmp"));
        assert_eq!(query.partial, "fo");
        assert_eq!(query.display_prefix, "/tmp/");

        let query = build_path_query("~/doc", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/home/me"));
        assert_eq!(query.partial, "doc");
        assert_eq!(query.display_prefix, "~/");

        let query = build_path_query("~", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/home/me"));
        assert_eq!(query.partial, "");
        assert_eq!(query.display_prefix, "~/");

        let query = build_path_query("sub/fi", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/work/dir/sub"));
        assert_eq!(query.partial, "fi");
        assert_eq!(query.display_prefix, "sub/");

        let query = build_path_query("fi", current, Some(home)).unwrap();
        assert_eq!(query.actual_dir, PathBuf::from("/work/dir"));
        assert_eq!(query.partial, "fi");
        assert_eq!(query.display_prefix, "");

        assert!(build_path_query("", current, Some(home)).is_none());
        assert!(build_path_query("ssh://host/tmp", current, Some(home)).is_none());
        assert!(build_path_query("~/x", current, None).is_none());
    }

    #[test]
    fn test_local_path_suggestions_sort_and_filter() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("alpha"))?;
        std::fs::create_dir_all(dir.path().join("beta"))?;
        std::fs::create_dir_all(dir.path().join(".hidden"))?;
        std::fs::write(dir.path().join("alpha.txt"), b"x")?;
        let query = build_path_query("al", dir.path(), None).unwrap();
        let suggestions = local_path_suggestions(&query).map_err(std::io::Error::other)?;
        assert_eq!(
            suggestions,
            vec![suggestion("alpha/", true), suggestion("alpha.txt", false),]
        );
        let all_query = build_path_query("x", dir.path(), None).unwrap();
        let all = local_path_suggestions(&all_query).map_err(std::io::Error::other)?;
        assert!(all.is_empty());
        let hidden_query = build_path_query(".h", dir.path(), None).unwrap();
        let hidden = local_path_suggestions(&hidden_query).map_err(std::io::Error::other)?;
        assert_eq!(hidden, vec![suggestion(".hidden/", true)]);
        let missing = build_path_query("missing/path", dir.path(), None).unwrap();
        assert!(local_path_suggestions(&missing).is_ok());
        let missing = local_path_suggestions(&missing).unwrap();
        assert!(missing.is_empty());
        Ok(())
    }

    #[test]
    fn test_backend_suggestions_and_recent_paths() {
        let query = PathQuery {
            actual_dir: PathBuf::from("/remote"),
            partial: "do".to_string(),
            display_prefix: "~/".to_string(),
        };
        let entries = vec![
            FileMetadata {
                path: PathBuf::from("/remote/docs"),
                display_name: None,
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            },
            FileMetadata {
                path: PathBuf::from("/remote/download.txt"),
                display_name: None,
                size: 1,
                is_dir: false,
                is_symlink: false,
                modified: None,
                hash: None,
            },
            FileMetadata {
                path: PathBuf::from("/remote/other"),
                display_name: None,
                size: 0,
                is_dir: true,
                is_symlink: false,
                modified: None,
                hash: None,
            },
        ];
        assert_eq!(
            backend_path_suggestions(&query, &entries),
            vec![
                suggestion("~/docs/", true),
                suggestion("~/download.txt", false),
            ]
        );

        let mut recent = Vec::new();
        record_recent_path(&mut recent, "/b".to_string());
        record_recent_path(&mut recent, "/a".to_string());
        record_recent_path(&mut recent, "/b".to_string());
        assert_eq!(recent, vec!["/b".to_string(), "/a".to_string()]);
        assert_eq!(
            recent_path_suggestions(&recent),
            vec![suggestion("/b", true), suggestion("/a", true)]
        );
    }

    #[test]
    fn test_ssh_host_suggestions() {
        let config = "Host obsidian ebine\n  User okin\nHost *.internal\nHost another\n";
        assert_eq!(
            ssh_host_suggestions("ssh://", Some(config)),
            vec![
                suggestion("ssh://another", true),
                suggestion("ssh://ebine", true),
                suggestion("ssh://obsidian", true),
            ]
        );
        assert_eq!(
            ssh_host_suggestions("ssh://ob", Some(config)),
            vec![suggestion("ssh://obsidian", true)]
        );
        assert_eq!(
            ssh_host_suggestions("ssh://obsidian", Some(config)),
            vec![suggestion("ssh://obsidian", true)]
        );
        assert!(ssh_host_suggestions("ssh://obsidian/", Some(config)).is_empty());
        assert!(ssh_host_suggestions("ssh://obsidian/tmp", Some(config)).is_empty());
        assert!(ssh_host_suggestions("/tmp", Some(config)).is_empty());
    }

    #[test]
    fn test_input_cursor_layout_scrolls_to_cursor() {
        assert_eq!(
            input_cursor_layout("abc", 3, 10),
            ("abc".to_string(), " ".to_string(), String::new())
        );
        assert_eq!(
            input_cursor_layout("abc", 1, 10),
            ("a".to_string(), "b".to_string(), "c".to_string())
        );
        assert_eq!(
            input_cursor_layout("abcdef", 6, 5),
            ("cdef".to_string(), " ".to_string(), String::new())
        );
        assert_eq!(
            input_cursor_layout("abcdef", 3, 4),
            ("abc".to_string(), "d".to_string(), String::new())
        );
        assert_eq!(prev_char_boundary("あa", 4), 3);
        assert_eq!(next_char_boundary("あa", 0), 3);
    }
}
