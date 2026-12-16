//! Per-OS locations for Nixxa's own files. Every OS has its case here, and each case is tested
//! on every OS.

use std::ffi::OsString;
use std::path::PathBuf;

/// The operating systems Nixxa places files for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Mac,
    Windows,
}

impl Platform {
    /// The OS this binary was built for. Other Unixes follow the Linux (XDG) layout.
    pub(crate) const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }
}

/// Where Nixxa's logs go: `<data dir>/nixxa/logs`.
pub(crate) fn log_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("logs"))
}

/// Where Nixxa's history lives: `<data dir>/nixxa/nixxa.db` (D-053).
pub(crate) fn db_path() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("nixxa.db"))
}

/// The encrypted file accounts live in when there is no OS keychain (D-090):
/// `<data dir>/nixxa/accounts.enc`.
pub(crate) fn accounts_file() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("accounts.enc"))
}

/// The file every change to the accounts is locked on (D-088): `<data dir>/nixxa/accounts.lock`.
pub(crate) fn accounts_lock() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("accounts.lock"))
}

/// The accounts pinned to workspaces (D-105): `<data dir>/nixxa/pins.json`.
pub(crate) fn pins_file() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("pins.json"))
}

/// Where agents' git worktrees live (Stage 13, D-150): `<data dir>/nixxa/worktrees`.
pub(crate) fn worktrees_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("worktrees"))
}

/// Where audit exports are written (#4, Stage 14): `<data dir>/nixxa/exports`.
pub(crate) fn exports_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("exports"))
}

/// The background service's socket (Stage 13, D-151): `<data dir>/nixxa/serve.sock`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn serve_socket() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("serve.sock"))
}

/// The user's own policy (#5, D-079): `<config dir>/nixxa/policy.toml`.
pub(crate) fn policy_path() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("policy.toml"))
}

/// The user's config: `<config dir>/nixxa/config.toml` (Stage 12).
pub(crate) fn config_file() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("config.toml"))
}

/// The user's slash-command templates: `<config dir>/nixxa/commands`.
pub(crate) fn commands_dir() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("commands"))
}

/// The user's own skills: `<config dir>/nixxa/skills`.
pub(crate) fn skills_dir() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("nixxa").join("skills"))
}

/// The per-user config directory:
/// * Linux: `$XDG_CONFIG_HOME`, else `~/.config`;
/// * macOS: `~/Library/Application Support`;
/// * Windows: `%APPDATA%`.
pub(crate) fn config_dir(os: Platform, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| env(name).map(PathBuf::from).filter(|path| path.is_absolute());
    match os {
        Platform::Linux => var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config"))),
        Platform::Mac => var("HOME").map(|home| home.join("Library").join("Application Support")),
        Platform::Windows => var("APPDATA"),
    }
}

/// The per-user data directory:
/// * Linux: `$XDG_DATA_HOME`, else `~/.local/share`;
/// * macOS: `~/Library/Application Support`;
/// * Windows: `%LOCALAPPDATA%`.
///
/// Relative or empty values are ignored, as the XDG spec requires.
pub(crate) fn data_dir(os: Platform, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| env(name).map(PathBuf::from).filter(|path| path.is_absolute());
    match os {
        Platform::Linux => var("XDG_DATA_HOME").or_else(|| var("HOME").map(|home| home.join(".local").join("share"))),
        Platform::Mac => var("HOME").map(|home| home.join("Library").join("Application Support")),
        Platform::Windows => var("LOCALAPPDATA"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// An absolute path in this OS's syntax, so `is_absolute` holds on every OS.
    fn abs(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn env(vars: &[(&str, PathBuf)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, PathBuf)> = vars.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone().into_os_string())
    }

    #[test]
    fn linux_prefers_xdg_data_home() {
        let env = env(&[("XDG_DATA_HOME", abs("xdg")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Linux, &env), Some(abs("xdg")));
    }

    #[test]
    fn linux_falls_back_to_local_share() {
        let env = env(&[("XDG_DATA_HOME", PathBuf::from("relative")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Linux, &env), Some(abs("home").join(".local").join("share")));
    }

    #[test]
    fn macos_uses_application_support() {
        let env = env(&[("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Mac, &env), Some(abs("home").join("Library").join("Application Support")));
    }

    #[test]
    fn windows_uses_local_app_data() {
        let env = env(&[("LOCALAPPDATA", abs("local")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Windows, &env), Some(abs("local")));
    }

    #[test]
    fn nothing_set_means_no_data_dir() {
        let env = env(&[]);
        for os in [Platform::Linux, Platform::Mac, Platform::Windows] {
            assert_eq!(data_dir(os, &env), None);
        }
    }

    #[test]
    fn the_history_lives_under_nixxa() {
        if let Some(path) = db_path() {
            assert!(path.ends_with(Path::new("nixxa").join("nixxa.db")));
        }
    }

    #[test]
    fn the_users_policy_lives_in_the_config_directory() {
        let linux = env(&[("XDG_CONFIG_HOME", abs("cfg")), ("HOME", abs("home"))]);
        assert_eq!(config_dir(Platform::Linux, &linux), Some(abs("cfg")));
        let home = env(&[("HOME", abs("home"))]);
        assert_eq!(config_dir(Platform::Linux, &home), Some(abs("home").join(".config")));
        assert_eq!(config_dir(Platform::Windows, &env(&[("APPDATA", abs("roaming"))])), Some(abs("roaming")));
    }

    #[test]
    fn logs_live_under_nixxa() {
        if let Some(dir) = log_dir() {
            assert!(dir.ends_with(Path::new("nixxa").join("logs")));
        }
    }
}
