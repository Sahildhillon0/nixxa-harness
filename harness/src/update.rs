//! Knowing about and installing a new release (Stage 17, D-189).
//!
//! **The check.** At most once a day, in the background after the TUI starts, Nixxa asks
//! GitHub's releases API for the latest release (drafts and pre-releases are never returned).
//! The answer is cached in `<data dir>/nixxa/update.json`, so a day's starts cost one request.
//! When it is newer, the status line shows it and the conversation says how to update. The
//! request carries no account, key or project data, only a generic User-Agent; GitHub sees the
//! address it comes from. It is off with `NIXXA_NO_UPDATE_CHECK` set (to anything but `0`) or
//! `update_check = false` in `config.toml`, and never runs with `--fake`, in CI or in the editor.
//!
//! **`nixxa update`.** Works out how this copy was installed. A package manager's copy
//! (Homebrew, Scoop, winget) or a cargo or source build is left to its own upgrade, and the
//! command for it is printed. A copy the install script put in place is replaced: the archive
//! for this OS and CPU and the release's `SHA256SUMS` are downloaded, the archive is refused
//! unless its SHA-256 matches, and the files beside the executable are swapped in. On Windows a
//! running `.exe` can't be overwritten, so it is renamed to `.old` first (and removed at a later
//! start).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const REPO: &str = "Sahildhillon0/nixxa-harness";
/// How long a check's answer is used before asking again.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the background check may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `nixxa update`'s downloads may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// A release version, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Version(pub(crate) u64, pub(crate) u64, pub(crate) u64);

impl Version {
    /// `1.2.3` or `v1.2.3`; anything else (a pre-release suffix included) is `None`.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().trim_start_matches('v').split('.');
        let mut next = || parts.next()?.parse::<u64>().ok();
        let version = Self(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }

    /// This build's version.
    pub(crate) fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Self(0, 0, 0))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The latest release, as GitHub says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Release {
    pub(crate) version: Version,
    /// The release's page, with its notes.
    pub(crate) url: String,
}

/// The day's answer, kept between starts.
#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    /// When it was asked, in seconds since the Unix epoch.
    checked: u64,
    latest: Release,
}

/// Whether the background check may run: not with `--fake`, nor when turned off.
pub(crate) fn enabled(fake: bool, config_off: bool, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let env_off = env("NIXXA_NO_UPDATE_CHECK").is_some_and(|value| !value.trim().is_empty() && value.trim() != "0");
    !fake && !config_off && !env_off
}

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("nixxa/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .map_err(|err| format!("couldn't set up the download: {err}"))
}

/// Asks GitHub for the latest release.
pub(crate) async fn latest() -> Result<Release, String> {
    let response = client(CHECK_TIMEOUT)?
        .get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| format!("couldn't reach GitHub: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub answered {}", response.status()));
    }
    let text = response.text().await.map_err(|err| format!("couldn't read GitHub's answer: {err}"))?;
    parse_release(&text)
}

/// The release in GitHub's answer.
pub(crate) fn parse_release(text: &str) -> Result<Release, String> {
    #[derive(Deserialize)]
    struct Raw {
        tag_name: String,
        html_url: String,
    }
    let raw: Raw = serde_json::from_str(text).map_err(|err| format!("GitHub's answer isn't a release: {err}"))?;
    let version = Version::parse(&raw.tag_name).ok_or_else(|| format!("`{}` isn't a version", raw.tag_name))?;
    Ok(Release { version, url: raw.html_url })
}

fn cache_path() -> Option<PathBuf> {
    crate::paths::serve_socket()?.parent().map(|dir| dir.join("update.json"))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The cached answer when it is less than a day old.
fn cached(path: &Path, now: u64) -> Option<Release> {
    let cache: Cache = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (now.saturating_sub(cache.checked) < DAY.as_secs()).then_some(cache.latest)
}

/// The day's answer: the cache when it is fresh, else GitHub's (then cached). `Some` only when
/// it is newer than this build. Any failure is quiet: a check that can't be made says nothing.
pub(crate) async fn check_daily() -> Option<Release> {
    let path = cache_path()?;
    let latest = match cached(&path, now()) {
        Some(latest) => latest,
        None => {
            let latest = latest().await.ok()?;
            // Only where Nixxa has started before: the check never makes the data directory.
            if path.parent().is_some_and(Path::exists) {
                let cache = Cache { checked: now(), latest: latest.clone() };
                if let Ok(text) = serde_json::to_string(&cache) {
                    let _ = std::fs::write(&path, text);
                }
            }
            latest
        }
    };
    (latest.version > Version::current()).then_some(latest)
}

/// What the conversation says about a newer release.
pub(crate) fn notice(release: &Release) -> String {
    format!(
        "Nixxa {} is available (this is {}): run `nixxa update` in a terminal. What's new: {}",
        release.version,
        Version::current(),
        release.url
    )
}

/// How this copy of Nixxa was installed, from where its executable is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Install {
    Homebrew,
    Scoop,
    Winget,
    Cargo,
    /// Built from a checkout (`target/debug`, `target/release`).
    Source,
    /// Put in place by the install script (or by hand): `nixxa update` replaces it.
    Standalone,
}

impl Install {
    pub(crate) fn of(exe: &Path) -> Self {
        let path = exe.to_string_lossy().replace('\\', "/").to_lowercase();
        if path.contains("/cellar/") || path.contains("/homebrew/") || path.contains("/linuxbrew/") {
            Self::Homebrew
        } else if path.contains("/scoop/apps/") {
            Self::Scoop
        } else if path.contains("/winget/packages/") || path.contains("/microsoft/winget/") {
            Self::Winget
        } else if path.contains("/.cargo/bin/") {
            Self::Cargo
        } else if path.contains("/target/debug/") || path.contains("/target/release/") {
            Self::Source
        } else {
            Self::Standalone
        }
    }

    /// The command that updates a copy installed this way, when it isn't `nixxa update`'s to do.
    pub(crate) fn command(self) -> Option<String> {
        match self {
            Self::Homebrew => Some("brew upgrade nixxa".into()),
            Self::Scoop => Some("scoop update nixxa".into()),
            Self::Winget => Some("winget upgrade Sahildhillon0.Nixxa".into()),
            Self::Cargo => {
                Some(format!("cargo install --locked --force --git https://github.com/{REPO} nixxa-harness"))
            }
            Self::Source => Some("git pull, then cargo build --release (in your checkout)".into()),
            Self::Standalone => None,
        }
    }
}

/// The release target this build is for, as the archives are named.
pub(crate) fn target() -> Result<&'static str, String> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        (os, arch) => return Err(format!("there is no release for {os} on {arch}")),
    })
}

/// The SHA-256 `sums` gives for `file`, in `sha256sum`'s format (`*name` too).
pub(crate) fn checksum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches('*') == file).then(|| hash.trim().to_lowercase())
    })
}

/// `nixxa update`: installs the latest release over this copy, or says how to.
pub(crate) async fn run() -> Result<(), String> {
    let exe = std::env::current_exe().and_then(|exe| exe.canonicalize()).map_err(|err| err.to_string())?;
    let install = Install::of(&exe);
    let latest = latest().await?;
    let current = Version::current();
    if latest.version <= current {
        println!("nixxa {current} is the latest release.");
        return Ok(());
    }
    println!("nixxa {} is available (this is {current}). What's new: {}", latest.version, latest.url);
    if let Some(command) = install.command() {
        println!("This copy was installed with {install:?}: update it with\n  {command}");
        return Ok(());
    }
    let dir = exe.parent().ok_or("the executable has no folder")?.to_path_buf();
    install_release(latest.version, &dir).await?;
    println!("Updated to nixxa {} in {}.", latest.version, shown(&dir));
    if crate::serve::is_running().await {
        println!("A background service is still running {current}: `nixxa --stop`, then start nixxa again.");
    }
    Ok(())
}

/// A folder as the user knows it: without Windows' `\\?\` prefix from `canonicalize`.
fn shown(dir: &Path) -> String {
    let text = dir.display().to_string();
    text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
}

/// The files a release's archive holds that live beside `nixxa`.
const FILES: [&str; 3] = ["nixxa", "nixxa-sandboxd", "nixxa-sandboxd-static"];

/// Downloads `version`'s archive for this target, checks it, and puts its files in `dir`.
/// `NIXXA_RELEASES_URL` replaces GitHub's releases URL, as for the install scripts.
pub(crate) async fn install_release(version: Version, dir: &Path) -> Result<(), String> {
    let target = target()?;
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let name = format!("nixxa-{version}-{target}");
    let releases = std::env::var("NIXXA_RELEASES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases"));
    let base = format!("{}/download/v{version}", releases.trim_end_matches('/'));
    let client = client(DOWNLOAD_TIMEOUT)?;
    let get = |url: String| {
        let client = client.clone();
        async move {
            let response = client.get(&url).send().await.map_err(|err| format!("{url}: {err}"))?;
            if !response.status().is_success() {
                return Err(format!("{url}: {}", response.status()));
            }
            response.bytes().await.map_err(|err| format!("{url}: {err}"))
        }
    };
    println!("Downloading {name}.{ext}");
    let archive = get(format!("{base}/{name}.{ext}")).await?;
    let sums = get(format!("{base}/SHA256SUMS")).await?;
    let want = checksum_for(&String::from_utf8_lossy(&sums), &format!("{name}.{ext}"))
        .ok_or_else(|| format!("SHA256SUMS has no line for {name}.{ext}"))?;
    let got: String = Sha256::digest(&archive).iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        return Err("the download's checksum doesn't match SHA256SUMS: nothing was changed".into());
    }

    let work = std::env::temp_dir().join(format!("nixxa-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|err| format!("{}: {err}", work.display()))?;
    let result = unpack_and_swap(&archive, &work, &format!("{name}.{ext}"), &name, dir);
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Unpacks the archive (with the system's `tar`, which reads zip files on Windows too) and
/// swaps each of [`FILES`] it holds into `dir`.
fn unpack_and_swap(archive: &[u8], work: &Path, file: &str, name: &str, dir: &Path) -> Result<(), String> {
    let path = work.join(file);
    std::fs::write(&path, archive).map_err(|err| format!("{}: {err}", path.display()))?;
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(&path)
        .arg("-C")
        .arg(work)
        .status()
        .map_err(|err| format!("couldn't run tar: {err}"))?;
    if !status.success() {
        return Err(format!("tar couldn't unpack {file}"));
    }
    let unpacked = work.join(name);
    let mut swapped = 0;
    for base in FILES {
        let file = if cfg!(windows) && base == "nixxa" { "nixxa.exe".to_string() } else { base.to_string() };
        let from = unpacked.join(&file);
        if !from.is_file() {
            continue;
        }
        swap(&from, &dir.join(&file)).map_err(|err| {
            format!("couldn't replace {} ({err}); run the install script again instead", dir.join(&file).display())
        })?;
        swapped += 1;
    }
    if swapped == 0 { Err(format!("{file} held none of nixxa's files")) } else { Ok(()) }
}

/// Puts `from` at `to`: copied beside it first, then renamed over it. A running executable
/// can't be replaced on Windows, so the old one is moved aside to `.old` first.
fn swap(from: &Path, to: &Path) -> std::io::Result<()> {
    let new = to.with_extension(new_extension(to));
    std::fs::copy(from, &new)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    if cfg!(windows) && to.exists() {
        let old = to.with_extension(old_extension(to));
        let _ = std::fs::remove_file(&old);
        std::fs::rename(to, &old)?;
        if let Err(err) = std::fs::rename(&new, to) {
            let _ = std::fs::rename(&old, to);
            return Err(err);
        }
        return Ok(());
    }
    std::fs::rename(&new, to)
}

fn new_extension(path: &Path) -> String {
    with_suffix(path, "new")
}

fn old_extension(path: &Path) -> String {
    with_suffix(path, "old")
}

/// `exe.new` for `nixxa.exe`, `new` for `nixxa`.
fn with_suffix(path: &Path, suffix: &str) -> String {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{ext}.{suffix}"),
        None => suffix.to_string(),
    }
}

/// Removes what a Windows update moved aside (`nixxa.exe.old`), once it no longer runs.
pub(crate) fn remove_leftovers() {
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) else {
        return;
    };
    for base in FILES {
        let file = if cfg!(windows) && base == "nixxa" { "nixxa.exe" } else { base };
        let to = dir.join(file);
        let _ = std::fs::remove_file(to.with_extension(old_extension(&to)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(Version::parse("v0.1.0"), Some(Version(0, 1, 0)));
        assert_eq!(Version::parse("1.12.3"), Some(Version(1, 12, 3)));
        assert_eq!(Version::parse("0.2.0-rc.1"), None, "a pre-release is never offered");
        assert_eq!(Version::parse("1.2"), None);
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn githubs_answer_is_read() {
        let release = parse_release(
            r#"{"tag_name":"v0.2.0","html_url":"https://github.com/x/y/releases/tag/v0.2.0","draft":false}"#,
        )
        .unwrap();
        assert_eq!(release.version, Version(0, 2, 0));
        assert!(release.url.ends_with("/v0.2.0"));
        assert!(parse_release(r#"{"message":"Not Found"}"#).is_err());
    }

    #[test]
    fn the_check_can_be_turned_off() {
        let none = |_: &str| None;
        let set = |value: &'static str| move |name: &str| (name == "NIXXA_NO_UPDATE_CHECK").then(|| value.to_string());
        assert!(enabled(false, false, &none));
        assert!(!enabled(true, false, &none), "never in the demo");
        assert!(!enabled(false, true, &none), "update_check = false");
        assert!(!enabled(false, false, &set("1")));
        assert!(enabled(false, false, &set("0")), "0 doesn't turn it off");
    }

    #[test]
    fn a_days_answer_is_reused_and_then_asked_again() {
        let dir = std::env::temp_dir().join(format!("nixxa-update-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("update.json");
        let latest = Release { version: Version(9, 0, 0), url: "u".into() };
        std::fs::write(&path, serde_json::to_string(&Cache { checked: 1_000, latest: latest.clone() }).unwrap())
            .unwrap();
        assert_eq!(cached(&path, 1_000 + 3_600), Some(latest));
        assert_eq!(cached(&path, 1_000 + DAY.as_secs()), None, "a day later it is asked again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_install_is_told_from_the_executables_path() {
        let of = |path: &str| Install::of(Path::new(path));
        assert_eq!(of("/opt/homebrew/Cellar/nixxa/0.1.0/bin/nixxa"), Install::Homebrew);
        assert_eq!(of("/home/linuxbrew/.linuxbrew/bin/nixxa"), Install::Homebrew);
        assert_eq!(of(r"C:\Users\me\scoop\apps\nixxa\current\nixxa.exe"), Install::Scoop);
        assert_eq!(
            of(r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\Sahildhillon0.Nixxa_x\nixxa.exe"),
            Install::Winget
        );
        assert_eq!(of("/home/me/.cargo/bin/nixxa"), Install::Cargo);
        assert_eq!(of("/home/me/src/nixxa-harness/target/release/nixxa"), Install::Source);
        assert_eq!(of("/home/me/.local/bin/nixxa"), Install::Standalone);
        assert_eq!(of(r"C:\Users\me\AppData\Local\Programs\nixxa\nixxa.exe"), Install::Standalone);
        assert!(Install::Standalone.command().is_none());
        assert!(Install::Homebrew.command().unwrap().contains("brew upgrade"));
    }

    #[test]
    fn checksums_are_found_in_either_form() {
        let sums = "AAA  nixxa-0.2.0-x86_64-pc-windows-msvc.zip\nbbb *nixxa-0.2.0-aarch64-apple-darwin.tar.gz\n";
        assert_eq!(checksum_for(sums, "nixxa-0.2.0-x86_64-pc-windows-msvc.zip").as_deref(), Some("aaa"));
        assert_eq!(checksum_for(sums, "nixxa-0.2.0-aarch64-apple-darwin.tar.gz").as_deref(), Some("bbb"));
        assert_eq!(checksum_for(sums, "nixxa-0.2.0-x86_64-apple-darwin.tar.gz"), None);
    }

    #[test]
    fn a_file_is_swapped_in_and_the_old_one_goes_aside_on_windows() {
        let dir = std::env::temp_dir().join(format!("nixxa-update-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("from.exe"), dir.join("nixxa.exe"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        swap(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(!dir.join("nixxa.exe.new").exists());
        assert_eq!(dir.join("nixxa.exe.old").exists(), cfg!(windows));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `nixxa update` does to itself on Windows: the executable is replaced while it runs.
    #[cfg(windows)]
    #[test]
    fn a_running_executable_is_replaced_on_windows() {
        let dir = std::env::temp_dir().join(format!("nixxa-update-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let to = dir.join("nixxa.exe");
        std::fs::copy(system.join("PING.EXE"), &to).unwrap();
        let mut running = std::process::Command::new(&to)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let from = dir.join("from.exe");
        std::fs::write(&from, "new").unwrap();
        let swapped = swap(&from, &to);
        let _ = running.kill();
        let _ = running.wait();
        swapped.expect("the running executable is moved aside and replaced");
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(dir.join("nixxa.exe.old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole of `nixxa update`'s install against the live v0.1.0 release (network).
    #[tokio::test]
    #[ignore = "downloads the real release"]
    async fn installs_the_live_release_into_a_folder() {
        let dir = std::env::temp_dir().join(format!("nixxa-update-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        install_release(Version(0, 1, 0), &dir).await.unwrap();
        let exe = dir.join(if cfg!(windows) { "nixxa.exe" } else { "nixxa" });
        let out = std::process::Command::new(&exe).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "nixxa 0.1.0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
