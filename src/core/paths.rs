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

/// Resolve the XDG state directory for tmado:
/// `$XDG_STATE_HOME/tmado`, or `~/.local/state/tmado`.
pub fn state_dir_from(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join(APP_DIR));
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join(APP_DIR),
    )
}

/// Resolve the cache database path:
/// `$XDG_CACHE_HOME/tmado/cache.db`, or `~/.cache/tmado/cache.db`.
pub fn cache_db_path_from(xdg_cache_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    cache_dir_from(xdg_cache_home, home).map(|dir| dir.join("cache.db"))
}

/// Resolve the OneDrive token path:
/// `$XDG_STATE_HOME/tmado/onedrive_token.json`, or
/// `~/.local/state/tmado/onedrive_token.json`.
pub fn token_path_from(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    state_dir_from(xdg_state_home, home).map(|dir| dir.join("onedrive_token.json"))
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
        assert_eq!(
            token_path_from(None, Some("/home/user")),
            Some(PathBuf::from(
                "/home/user/.local/state/tmado/onedrive_token.json"
            ))
        );
        assert_eq!(token_path_from(Some(""), None), None);
    }
}
