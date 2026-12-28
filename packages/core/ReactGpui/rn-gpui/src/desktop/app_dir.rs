//! Where the app keeps small files of its own.

use std::path::PathBuf;

/// `<per-user config dir>/rn-gpui`, which holds window state, I18nManager
/// settings and the single-instance lock. `RN_GPUI_APP_DATA_DIR` replaces the
/// per-user config dir.
pub fn app_dir() -> PathBuf {
    app_dir_in(data_dir_override())
}

/// The folder `RN_GPUI_APP_DATA_DIR` names, when it is set and not empty.
pub fn data_dir_override() -> Option<PathBuf> {
    std::env::var_os("RN_GPUI_APP_DATA_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

fn app_dir_in(override_dir: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.join("rn-gpui");
    }
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    base.unwrap_or_else(std::env::temp_dir).join("rn-gpui")
}

/// The app's own folder for files it can rebuild: `<per-user cache dir>/<app id>`.
/// `RN_GPUI_APP_DATA_DIR` moves it to `$RN_GPUI_APP_DATA_DIR/cache/<app id>`.
/// `None` when the user has no cache dir.
pub fn app_cache_dir(app_id: &str) -> Option<PathBuf> {
    app_cache_dir_in(data_dir_override(), app_id)
}

fn app_cache_dir_in(override_dir: Option<PathBuf>, app_id: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let user_cache =
        || std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Caches"));
    #[cfg(target_os = "windows")]
    let user_cache = || std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let user_cache = || {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
    };
    let base = override_dir
        .map(|dir| dir.join("cache"))
        .or_else(user_cache)?;
    let name = app_id.replace(
        |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'),
        "_",
    );
    Some(base.join(if name.trim_matches('.').is_empty() {
        "react-native-gpui"
    } else {
        &name
    }))
}

/// An app id as a file name part.
pub fn safe_id(app_id: &str) -> String {
    app_id.replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "_",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_replaces_the_base_folder() {
        assert_eq!(
            app_dir_in(Some(PathBuf::from("/data/one"))),
            PathBuf::from("/data/one").join("rn-gpui")
        );
        assert_ne!(app_dir_in(None), PathBuf::from("/data/one").join("rn-gpui"));
    }

    #[test]
    fn each_app_has_its_own_cache_folder() {
        let cache_of = |id| app_cache_dir_in(Some(PathBuf::from("/data/one")), id).unwrap();
        let base = PathBuf::from("/data/one").join("cache");
        assert_eq!(cache_of("sh.paseo.gpui"), base.join("sh.paseo.gpui"));
        assert_eq!(cache_of("../other"), base.join(".._other"));
        assert_eq!(cache_of(".."), base.join("react-native-gpui"));
    }
}
