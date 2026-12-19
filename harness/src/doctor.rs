//! `nixxa doctor` (Stage 17, D-186): checks this machine's setup without opening the TUI and
//! says what to fix. Each check prints one line, `ok`, `warn` or `FAIL`, with what to do when
//! it isn't ok; the command exits non-zero only when something would stop Nixxa working.
//! Nothing is changed: no file is created, no keychain entry written, no session started.

use std::path::{Path, PathBuf};

use nixxa_accounts::StorageStatus;
use nixxa_contracts::Credentials as _;

use crate::settings::Settings;

/// How one check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Ok,
    /// Works, but something is missing or weaker than it could be.
    Warn,
    /// Nixxa can't work like this.
    Fail,
}

/// One check's line, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) status: Status,
    pub(crate) what: &'static str,
    pub(crate) said: String,
    pub(crate) fix: Option<String>,
}

impl Check {
    fn ok(what: &'static str, said: impl Into<String>) -> Self {
        Self { status: Status::Ok, what, said: said.into(), fix: None }
    }

    fn warn(what: &'static str, said: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { status: Status::Warn, what, said: said.into(), fix: Some(fix.into()) }
    }

    fn fail(what: &'static str, said: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { status: Status::Fail, what, said: said.into(), fix: Some(fix.into()) }
    }
}

/// Runs every check, prints them, and says whether none failed.
pub(crate) async fn run(settings: &Settings) -> bool {
    println!("nixxa {} on {} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    let checks = checks(settings).await;
    for check in &checks {
        println!("{}", line(check));
    }
    let failed = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warned = checks.iter().filter(|c| c.status == Status::Warn).count();
    println!();
    match (failed, warned) {
        (0, 0) => println!("Everything is ready."),
        (0, n) => println!("Ready, with {n} thing{} to look at.", if n == 1 { "" } else { "s" }),
        (n, _) => println!("{n} problem{} to fix before Nixxa can work.", if n == 1 { "" } else { "s" }),
    }
    failed == 0
}

/// A check as it is printed.
pub(crate) fn line(check: &Check) -> String {
    let mark = match check.status {
        Status::Ok => "  ok  ",
        Status::Warn => " warn ",
        Status::Fail => " FAIL ",
    };
    let mut line = format!("[{mark}] {:<12} {}", check.what, check.said);
    if let Some(fix) = &check.fix {
        line.push_str(&format!("\n{:>22}→ {fix}", ""));
    }
    line
}

async fn checks(settings: &Settings) -> Vec<Check> {
    let mut checks = vec![config(crate::paths::config_file()), data(crate::paths::db_path())];
    checks.push(history(crate::paths::db_path()).await);
    checks.push(sandbox(crate::workplace::sandbox_summary()));
    checks.push(directory());
    checks.push(accounts(settings).await);
    checks.push(git(on_path("git")));
    checks.push(service(crate::serve::is_running().await));
    checks
}

/// `config.toml`: absent is fine; one that can't be read or understood is not, since nothing
/// from it would be used (and sessions would start in Ask).
pub(crate) fn config(path: Option<PathBuf>) -> Check {
    let Some(path) = path else {
        return Check::warn(
            "config",
            "no config directory",
            "set XDG_CONFIG_HOME or HOME (APPDATA on Windows) to have a config.toml",
        );
    };
    if !path.exists() {
        return Check::ok("config", format!("none at {} (the defaults are used)", path.display()));
    }
    let (config, problems) = crate::config::read(Some(&path));
    if problems.is_empty() {
        let servers = config.mcp.len();
        return Check::ok(
            "config",
            format!(
                "{}: sessions start in {:?}; {servers} MCP server{}",
                path.display(),
                config.default_mode,
                if servers == 1 { "" } else { "s" }
            ),
        );
    }
    Check::fail(
        "config",
        format!("{}: {}", path.display(), problems.join("; ")),
        "fix the file, or move it away to use the defaults",
    )
}

/// The data directory: where history, accounts, memory and logs go. It must exist or be
/// creatable, and be writable.
pub(crate) fn data(db: Option<PathBuf>) -> Check {
    let Some(dir) = db.as_deref().and_then(Path::parent).map(Path::to_path_buf) else {
        return Check::fail("data", "no data directory", "set XDG_DATA_HOME or HOME (LOCALAPPDATA on Windows)");
    };
    match writable(&dir) {
        Ok(true) => Check::ok("data", dir.display().to_string()),
        Ok(false) => Check::ok("data", format!("{} (made on first start)", dir.display())),
        Err(err) => Check::fail("data", format!("{} can't be written: {err}", dir.display()), "fix its permissions"),
    }
}

/// Whether `dir` can be written: `Ok(false)` when it doesn't exist yet but its nearest existing
/// parent can be written. Writes and removes one temporary file; changes nothing else.
fn writable(dir: &Path) -> std::io::Result<bool> {
    let existing = dir.ancestors().find(|dir| dir.exists()).unwrap_or(dir);
    let probe = existing.join(format!(".nixxa-doctor-{}", std::process::id()));
    std::fs::write(&probe, b"")?;
    let _ = std::fs::remove_file(&probe);
    Ok(existing == dir)
}

/// The history database opens (it is migrated on the way, as a start would).
async fn history(db: Option<PathBuf>) -> Check {
    let Some(db) = db else { return Check::warn("history", "nowhere to keep it", "see the data line") };
    if !db.exists() {
        return Check::ok("history", "none yet (made on first start)");
    }
    match nixxa_db::SqliteStore::open(db.clone()).await {
        Ok(_) => Check::ok("history", db.display().to_string()),
        Err(err) => {
            Check::fail("history", format!("{}: {err}", db.display()), "move the file away to start a new history")
        }
    }
}

/// Which sandbox the sandboxed places would use, or why there is none. Without one, This
/// directory and the demo still work, so it is a warning.
pub(crate) fn sandbox(summary: Result<String, String>) -> Check {
    match summary {
        Ok(said) => Check::ok("sandbox", said),
        Err(why) => Check::warn("sandbox", "none: only This directory (no isolation) can be used", why),
    }
}

/// Whether this directory can be worked in (the workspace guard: not home, not a system
/// folder, not Nixxa's own).
fn directory() -> Check {
    let Ok(here) = std::env::current_dir() else {
        return Check::warn("this folder", "the current directory can't be read", "start Nixxa in a project folder");
    };
    match crate::workplace::directory_problem(&here) {
        None => Check::ok("this folder", here.display().to_string()),
        Some(why) => {
            Check::warn("this folder", format!("{}: {why}", here.display()), "start Nixxa in a project folder")
        }
    }
}

/// Whether accounts can be kept, and whether there is one to use.
async fn accounts(settings: &Settings) -> Check {
    let models = match crate::wiring::Models::new(settings) {
        Ok(models) => models,
        Err(err) => return Check::fail("accounts", err, "see the log for more"),
    };
    let env: Vec<&str> = settings.env_keys.iter().map(|(provider, _)| *provider).collect();
    let from_env =
        if env.is_empty() { String::new() } else { format!("; keys from the environment: {}", env.join(", ")) };
    match models.storage().await {
        StorageStatus::Ready => {}
        StorageStatus::NoKeychain(why) => {
            return Check::warn(
                "accounts",
                format!("no OS keychain ({why}){from_env}"),
                "accounts are kept in an encrypted file instead; you'll be asked for its passphrase",
            );
        }
        StorageStatus::Locked(why) => {
            return Check::fail(
                "accounts",
                format!("the keychain is locked: {why}"),
                "unlock it (or allow Nixxa) and run again",
            );
        }
        StorageStatus::Unreadable(why) => {
            return Check::fail(
                "accounts",
                format!("the account list can't be read: {why}"),
                "see the log; it is never overwritten",
            );
        }
    }
    match models.credentials.list(None).await {
        Ok(list) if list.is_empty() => Check::warn(
            "accounts",
            "none yet",
            "start nixxa and press ctrl-a, then a, to add one (or set ANTHROPIC_API_KEY or another provider's key)",
        ),
        Ok(list) => {
            let names: Vec<String> = list.iter().map(|info| info.account.to_string()).collect();
            Check::ok("accounts", format!("{}{from_env}", names.join(", ")))
        }
        Err(err) => Check::fail("accounts", err.to_string(), "see the log for more"),
    }
}

/// `git`: agent memory and worktrees need it; everything else works without.
pub(crate) fn git(found: Option<PathBuf>) -> Check {
    match found {
        Some(path) => Check::ok("git", path.display().to_string()),
        None => Check::warn("git", "not found on PATH", "install git for agent memory and worktrees"),
    }
}

fn service(running: bool) -> Check {
    Check::ok("service", if running { "a background service is running (nixxa --stop ends it)" } else { "not running" })
}

/// The first `program` on `PATH` (with Windows' executable extensions).
fn on_path(program: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        exts.split(';').filter(|e| !e.is_empty()).map(|ext| format!("{program}{}", ext.to_lowercase())).collect()
    } else {
        vec![program.to_string()]
    };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nixxa-doctor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_config_is_fine_and_a_broken_one_fails() {
        let dir = scratch("config");
        assert_eq!(config(Some(dir.join("config.toml"))).status, Status::Ok);
        std::fs::write(dir.join("config.toml"), "default_mode = \"plan\"\n").unwrap();
        let good = config(Some(dir.join("config.toml")));
        assert_eq!(good.status, Status::Ok, "{good:?}");
        assert!(good.said.contains("Plan"), "{}", good.said);
        std::fs::write(dir.join("config.toml"), "default_mode = [\n").unwrap();
        let broken = config(Some(dir.join("config.toml")));
        assert_eq!(broken.status, Status::Fail);
        assert!(broken.fix.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_data_directory_may_not_exist_yet_and_nothing_is_left_behind() {
        let dir = scratch("data");
        let db = dir.join("nixxa").join("history.db");
        let check = data(Some(db));
        assert_eq!(check.status, Status::Ok);
        assert!(check.said.contains("made on first start"), "{}", check.said);
        assert!(!dir.join("nixxa").exists(), "doctor made the directory");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the probe file was left");
        assert_eq!(data(None).status, Status::Fail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_sandbox_is_a_warning_that_says_why() {
        assert_eq!(sandbox(Ok("bubblewrap".into())).status, Status::Ok);
        let none = sandbox(Err("bwrap isn't installed".into()));
        assert_eq!(none.status, Status::Warn);
        assert_eq!(none.fix.as_deref(), Some("bwrap isn't installed"));
    }

    #[test]
    fn lines_show_the_status_and_the_fix() {
        let shown = line(&Check::fail("config", "broken", "fix it"));
        assert!(shown.starts_with("[ FAIL ] config"), "{shown}");
        assert!(shown.contains("→ fix it"), "{shown}");
        assert!(!line(&Check::ok("git", "/usr/bin/git")).contains('→'));
        assert_eq!(git(None).status, Status::Warn);
    }
}
