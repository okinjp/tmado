use std::path::PathBuf;

const APP_DIR: &str = "tmado";

/// Resolve the XDG cache directory for tmado:
/// `$XDG_CACHE_HOME/tmado`, or `~/.cache/tmado`.
pub fn cache_dir_from(xdg_cache_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_cache_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join(APP_DIR));
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join(".cache").join(APP_DIR))
}

/// Resolve the state directory for tmado:
/// `$XDG_STATE_HOME/tmado`, `~/Library/Application Support/tmado` on macOS,
/// or `~/.local/state/tmado` on other Unix platforms.
fn state_dir_from_platform(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join(APP_DIR));
    }
    let home = home.filter(|value| !value.is_empty())?;
    if is_macos {
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(APP_DIR),
        )
    } else {
        Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join(APP_DIR),
        )
    }
}

/// Resolve the cache database path:
/// `$XDG_CACHE_HOME/tmado/cache.db`, or `~/.cache/tmado/cache.db`.
pub fn cache_db_path_from(xdg_cache_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    cache_dir_from(xdg_cache_home, home).map(|dir| dir.join("cache.db"))
}

fn token_path_platform(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Option<PathBuf> {
    state_dir_from_platform(xdg_state_home, home, is_macos)
        .map(|dir| dir.join("onedrive_token.json"))
}

/// Resolve the OneDrive token path:
/// `$XDG_STATE_HOME/tmado/onedrive_token.json`,
/// `~/Library/Application Support/tmado/onedrive_token.json` on macOS, or
/// `~/.local/state/tmado/onedrive_token.json` on other Unix platforms.
pub fn token_path_from(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    token_path_platform(xdg_state_home, home, cfg!(target_os = "macos"))
}

fn legacy_token_path_platform(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Option<PathBuf> {
    if !is_macos || xdg_state_home.filter(|value| !value.is_empty()).is_some() {
        return None;
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join(APP_DIR)
            .join("onedrive_token.json"),
    )
}

fn token_path_candidates_platform(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Vec<PathBuf> {
    let Some(primary) = token_path_platform(xdg_state_home, home, is_macos) else {
        return Vec::new();
    };
    let mut candidates = vec![primary.clone()];
    if let Some(legacy) = legacy_token_path_platform(xdg_state_home, home, is_macos) {
        if legacy != primary {
            candidates.push(legacy);
        }
    }
    candidates
}

fn resolve_token_path_platform(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Option<PathBuf> {
    let candidates = token_path_candidates_platform(xdg_state_home, home, is_macos);
    candidates
        .iter()
        .find(|path| path.exists())
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

/// Resolve an existing OneDrive token path, preferring the primary location
/// and falling back to the legacy macOS `~/.local/state` path when needed.
pub fn resolve_token_path_from(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    resolve_token_path_platform(xdg_state_home, home, cfg!(target_os = "macos"))
}

pub fn cache_db_path() -> Option<PathBuf> {
    cache_db_path_from(
        std::env::var("XDG_CACHE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

pub fn token_path() -> Option<PathBuf> {
    token_path_from(
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

pub fn existing_token_path() -> Option<PathBuf> {
    resolve_token_path_from(
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_db_path_prefers_xdg_and_falls_back_to_home() {
        assert_eq!(
            cache_db_path_from(Some("/tmp/xdg-cache"), Some("/home/user")),
            Some(PathBuf::from("/tmp/xdg-cache/tmado/cache.db"))
        );
        assert_eq!(
            cache_db_path_from(None, Some("/home/user")),
            Some(PathBuf::from("/home/user/.cache/tmado/cache.db"))
        );
        assert_eq!(
            cache_db_path_from(Some(""), Some("/home/user")),
            Some(PathBuf::from("/home/user/.cache/tmado/cache.db"))
        );
        assert_eq!(cache_db_path_from(Some(""), None), None);
    }

    #[test]
    fn test_token_path_prefers_xdg_state_and_falls_back_to_home() {
        assert_eq!(
            token_path_from(Some("/tmp/xdg-state"), Some("/home/user")),
            Some(PathBuf::from("/tmp/xdg-state/tmado/onedrive_token.json"))
        );
        let expected = if cfg!(target_os = "macos") {
            PathBuf::from("/home/user/Library/Application Support/tmado/onedrive_token.json")
        } else {
            PathBuf::from("/home/user/.local/state/tmado/onedrive_token.json")
        };
        assert_eq!(token_path_from(None, Some("/home/user")), Some(expected));
        assert_eq!(token_path_from(Some(""), None), None);
    }

    #[test]
    fn test_macos_state_dir_uses_application_support_unless_xdg_set() {
        let primary =
            PathBuf::from("/Users/me/Library/Application Support/tmado/onedrive_token.json");
        let legacy = PathBuf::from("/Users/me/.local/state/tmado/onedrive_token.json");
        assert_eq!(
            token_path_platform(None, Some("/Users/me"), true),
            Some(primary.clone())
        );
        assert_eq!(
            token_path_platform(Some(""), Some("/Users/me"), true),
            Some(primary.clone())
        );
        assert_eq!(
            token_path_platform(Some("/tmp/xdg-state"), Some("/Users/me"), true),
            Some(PathBuf::from("/tmp/xdg-state/tmado/onedrive_token.json"))
        );
        assert_eq!(
            token_path_candidates_platform(None, Some("/Users/me"), true),
            vec![primary, legacy]
        );
        assert_eq!(
            token_path_candidates_platform(Some("/tmp/xdg-state"), Some("/Users/me"), true),
            vec![PathBuf::from("/tmp/xdg-state/tmado/onedrive_token.json")]
        );
        assert_eq!(
            token_path_candidates_platform(None, Some("/home/user"), false),
            vec![PathBuf::from(
                "/home/user/.local/state/tmado/onedrive_token.json"
            )]
        );
    }

    #[test]
    fn test_resolve_token_path_prefers_primary_then_legacy_macos() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().to_str().unwrap();
        let legacy = dir.path().join(".local/state/tmado/onedrive_token.json");
        std::fs::create_dir_all(legacy.parent().unwrap())?;
        std::fs::write(&legacy, b"{}")?;
        assert_eq!(
            resolve_token_path_platform(None, Some(home), true),
            Some(legacy)
        );
        let primary = dir
            .path()
            .join("Library/Application Support/tmado/onedrive_token.json");
        std::fs::create_dir_all(primary.parent().unwrap())?;
        std::fs::write(&primary, b"{}")?;
        assert_eq!(
            resolve_token_path_platform(None, Some(home), true),
            Some(primary)
        );
        Ok(())
    }
}
