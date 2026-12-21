//! Git worktrees (Stage 13, D-150): one per agent, so two agents never write the same
//! directory at once (#6). The harness makes them on the host, under the data directory, and
//! each tab's sandbox mounts its own.
//!
//! A worktree is a new branch (`nixxa/work-N`) from the repository's `HEAD`, in
//! `<data dir>/nixxa/worktrees/<repo>/work-N`. Merging it back is the user's decision, from
//! the review (`ctrl-r`, [`crate::worktree_view`]): the agent's changes are committed there
//! first, then merged into the branch the repository has checked out (or the worktree is
//! removed, its changes lost).

use std::path::{Path, PathBuf};
use std::process::Command;

/// A repository's worktrees that Nixxa made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktrees {
    repo: PathBuf,
    dir: PathBuf,
}

/// One worktree on its own branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    pub branch: String,
    pub path: PathBuf,
}

impl Worktrees {
    /// The repository `root` is in (if any), with its worktrees under the data directory.
    pub(crate) fn discover(root: &Path) -> Option<Self> {
        let repo = repository(root)?;
        let name = repo.file_name()?.to_string_lossy().into_owned();
        // Resolved now: git prints canonical paths, and a data directory reached through a
        // link (macOS's /var, a symlinked home) would never match them.
        let dir = real(&crate::paths::worktrees_dir()?.join(name));
        Some(Self { repo, dir })
    }

    /// The same, with the repository and directory given: tests keep their worktrees in a
    /// throwaway folder instead of the user's data directory.
    #[cfg(test)]
    pub(crate) fn at(repo: PathBuf, dir: PathBuf) -> Self {
        Self { repo: real(&repo), dir: real(&dir) }
    }

    /// Makes a worktree on a new branch from `HEAD`. Blocking (git runs).
    pub(crate) fn create(&self) -> Result<Worktree, String> {
        self.create_named("work")
    }

    /// Makes a worktree on a new `nixxa/<kind>-N` branch from `HEAD`, in `<kind>-N` under the
    /// worktrees directory: `work` for a tab, `worker` for a subagent (D-201). Blocking.
    pub(crate) fn create_named(&self, kind: &str) -> Result<Worktree, String> {
        std::fs::create_dir_all(&self.dir).map_err(|err| format!("{} can't be made: {err}", self.dir.display()))?;
        let dir = real(&self.dir);
        for number in 1..=999 {
            let branch = format!("nixxa/{kind}-{number}");
            let taken = git(&self.repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
            let path = dir.join(format!("{kind}-{number}"));
            if taken || path.exists() {
                continue;
            }
            git(&self.repo, &["worktree", "add", "-b", &branch, &path.to_string_lossy(), "HEAD"])?;
            return Ok(Worktree { branch, path: real(&path) });
        }
        Err("no free worktree name".into())
    }

    /// Nixxa's worktrees of this repository, in path order. Blocking.
    pub(crate) fn list(&self) -> Vec<Worktree> {
        let out = git(&self.repo, &["worktree", "list", "--porcelain"]).unwrap_or_default();
        let mut found: Vec<Worktree> = Vec::new();
        let (mut path, mut branch) = (None, None);
        for line in out.lines().chain([""]) {
            if let Some(shown) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(shown));
            } else if let Some(name) = line.strip_prefix("branch refs/heads/") {
                branch = Some(name.to_string());
            } else if line.is_empty() {
                if let (Some(path), Some(branch)) = (path.take(), branch.take()) {
                    // Resolved like `dir`, whatever form git printed it in.
                    let path = real(&path);
                    if path.starts_with(&self.dir) {
                        found.push(Worktree { branch, path });
                    }
                }
            }
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    /// The git directory of a worktree, from the repository's own records (never from the
    /// worktree's `.git`, which the agent can replace).
    fn git_dir(&self, worktree: &Worktree) -> Result<PathBuf, String> {
        let common = git(&self.repo, &["rev-parse", "--git-common-dir"])?;
        let common = PathBuf::from(common.trim());
        let common = if common.is_absolute() { common } else { self.repo.join(common) };
        // The worktree's own path resolved, but never its `.git`: the agent can make that a
        // link to another worktree's, and following it would pick that worktree's records.
        let wanted = real(&worktree.path).join(".git");
        let entries = std::fs::read_dir(common.join("worktrees"))
            .map_err(|err| format!("the repository has no worktree records: {err}"))?;
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(said) = std::fs::read_to_string(dir.join("gitdir")) else { continue };
            let said = PathBuf::from(said.trim());
            // Resolve only the record's directory (the host wrote it), never the `.git` it names.
            let said = match (said.parent(), said.file_name()) {
                (Some(parent), Some(name)) => real(parent).join(name),
                _ => said,
            };
            if said == wanted {
                return Ok(dir);
            }
        }
        Err(format!("no git records for {}", worktree.path.display()))
    }

    /// Runs git on a worktree with the git directory and work tree the host knows, so nothing
    /// the agent writes in the worktree (its `.git` above all) can make git run a program or
    /// read another repository on the host.
    fn worktree_git(&self, worktree: &Worktree, args: &[&str]) -> Result<String, String> {
        let dir = self.git_dir(worktree)?;
        let git_dir = format!("--git-dir={}", dir.display());
        let work_tree = format!("--work-tree={}", worktree.path.display());
        let mut all: Vec<&str> = vec![&git_dir, &work_tree];
        all.extend(args);
        git(&self.repo, &all)
    }

    /// The commit a worktree branched from: the common ancestor of its branch and the
    /// repository's `HEAD` now.
    fn base(&self, worktree: &Worktree) -> Result<String, String> {
        let head = git(&self.repo, &["rev-parse", "HEAD"])?;
        self.worktree_git(worktree, &["merge-base", "HEAD", head.trim()]).map(|base| base.trim().to_string())
    }

    /// What changed in a worktree, one line (files changed, insertions, deletions), counting new
    /// files too. Blocking.
    pub(crate) fn stat(&self, worktree: &Worktree) -> String {
        let Ok(base) = self.base(worktree) else {
            return "its changes can't be counted (no common history with the repository)".into();
        };
        let tracked = self.worktree_git(worktree, &["diff", "--shortstat", &base]).unwrap_or_default();
        let tracked = tracked.trim();
        let new = new_files_of(self, worktree);
        let new_part = match new.len() {
            0 => String::new(),
            1 => ", 1 new file".to_string(),
            n => format!(", {n} new files"),
        };
        if tracked.is_empty() && new_part.is_empty() {
            "no changes".into()
        } else if tracked.is_empty() {
            new_part.trim_start_matches(", ").to_string()
        } else {
            format!("{tracked}{new_part}")
        }
    }

    /// Everything changed in a worktree since it branched: the full diff, new files named at
    /// the end (they have no diff until they are added), cut at [`DIFF_CAP`]. Blocking.
    pub(crate) fn diff(&self, worktree: &Worktree) -> String {
        let Ok(base) = self.base(worktree) else {
            return "no common history with the repository".into();
        };
        let mut out = self.worktree_git(worktree, &["diff", &base]).unwrap_or_default();
        for file in new_files_of(self, worktree) {
            out.push_str(&format!("\nnew file: {file}\n"));
        }
        if out.trim().is_empty() {
            return "no changes".into();
        }
        if out.len() > DIFF_CAP {
            let cut = (0..=DIFF_CAP).rev().find(|&at| out.is_char_boundary(at)).unwrap_or(0);
            out.truncate(cut);
            out.push_str("\n[the diff is cut here]");
        }
        out
    }

    /// Commits what the agent left in a worktree and merges its branch into the branch the
    /// repository has checked out. A conflict is aborted, leaving nothing half-merged.
    /// Blocking.
    pub(crate) fn merge(&self, worktree: &Worktree) -> Result<String, String> {
        let left = self.worktree_git(worktree, &["status", "--porcelain"])?;
        if !left.trim().is_empty() {
            self.worktree_git(worktree, &["add", "-A"])?;
            self.worktree_git(worktree, &["commit", "-q", "-m", &format!("nixxa: work from {}", worktree.branch)])?;
        }
        let message = format!("Merge {} (Nixxa)", worktree.branch);
        match git(&self.repo, &["merge", "--no-ff", "-m", &message, &worktree.branch]) {
            Ok(out) if out.trim().is_empty() => Ok(format!("Merged {}.", worktree.branch)),
            Ok(out) => Ok(format!("Merged {}: {}", worktree.branch, out.trim())),
            Err(why) => {
                let _ = git(&self.repo, &["merge", "--abort"]);
                Err(format!("can't merge {}: {why}. Nothing was merged.", worktree.branch))
            }
        }
    }

    /// Removes a worktree and its branch (its changes, if unmerged, are lost). Blocking.
    pub(crate) fn remove(&self, worktree: &Worktree) -> Result<String, String> {
        git(&self.repo, &["worktree", "remove", "--force", &worktree.path.to_string_lossy()])?;
        Ok(match git(&self.repo, &["branch", "-D", &worktree.branch]) {
            Ok(_) => format!("Removed {} and its branch {}.", worktree.path.display(), worktree.branch),
            Err(why) => format!("Removed {} (its branch stays: {why}).", worktree.path.display()),
        })
    }
}

/// The most of a diff the review keeps.
const DIFF_CAP: usize = 200 * 1024;

/// `path` with its existing part resolved through links, so paths git prints later compare
/// equal (git prints canonical paths).
pub(crate) fn real(path: &Path) -> PathBuf {
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut at = path;
    loop {
        if let Ok(resolved) = at.canonicalize() {
            let mut out = without_verbatim(resolved);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Windows' `canonicalize` gives verbatim paths (`\\?\C:\…`), which git can't use; a drive
/// path is given back plain. Elsewhere, and for verbatim UNC paths, `path` as it is.
fn without_verbatim(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// The top of the git repository `root` is in, if it is in one.
pub(crate) fn repository(root: &Path) -> Option<PathBuf> {
    let out = git(root, &["rev-parse", "--show-toplevel"]).ok()?;
    let repo = PathBuf::from(out.trim());
    repo.is_dir().then_some(repo)
}

/// Files a worktree has that git doesn't know yet, in path order.
fn new_files_of(trees: &Worktrees, worktree: &Worktree) -> Vec<String> {
    trees
        .worktree_git(worktree, &["ls-files", "--others", "--exclude-standard"])
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Runs git in `dir` with no terminal prompt, returning its stdout or its error words.
///
/// No file monitor and no hooks, ever: the repository is inside the workspace, which the agent
/// can write, and either would run the agent's program on the host.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .output()
        .map_err(|err| format!("git can't run: {err}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if why.is_empty() { format!("git {} failed", args.join(" ")) } else { why });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway git repository with one commit, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nixxa-worktree-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Self(dir);
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "Nixxa Test"][..],
                &["config", "user.email", "nixxa@example.invalid"][..],
                // Files as written, whatever the machine's git does with line endings.
                &["config", "core.autocrlf", "false"][..],
            ] {
                git(repo.path(), args).unwrap();
            }
            std::fs::write(repo.path().join("file.txt"), "one\n").unwrap();
            git(repo.path(), &["add", "-A"]).unwrap();
            git(repo.path(), &["commit", "-q", "-m", "first"]).unwrap();
            repo
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            // The worktrees are a sibling directory (as they are outside the repo in Nixxa).
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.0.with_extension("worktrees"));
        }
    }

    fn trees(repo: &Repo) -> Worktrees {
        // Resolved, as `discover` does: a temporary directory can be a short or linked path.
        Worktrees { repo: repo.path().to_path_buf(), dir: real(&repo.path().with_extension("worktrees")) }
    }

    fn git_available() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    #[test]
    fn a_worktree_is_made_on_its_own_branch_listed_and_counted() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("make");
        let trees = trees(&repo);
        assert!(trees.list().is_empty(), "none yet");
        let first = trees.create().unwrap();
        let second = trees.create().unwrap();
        assert_ne!(first.branch, second.branch);
        assert_eq!(trees.list(), vec![first.clone(), second.clone()]);
        assert_eq!(trees.stat(&first), "no changes");
        assert_eq!(trees.diff(&first), "no changes");
        // An edit and a new file, uncommitted, are both counted and shown.
        std::fs::write(first.path.join("file.txt"), "two\n").unwrap();
        std::fs::write(first.path.join("new.txt"), "new\n").unwrap();
        let stat = trees.stat(&first);
        assert!(stat.contains("1 file changed") && stat.contains("1 new file"), "{stat}");
        let diff = trees.diff(&first);
        assert!(diff.contains("-one") && diff.contains("+two"), "{diff}");
        assert!(diff.contains("new file: new.txt"), "{diff}");
        assert_eq!(trees.stat(&second), "no changes", "each worktree is its own");
    }

    #[test]
    fn merging_commits_the_worktree_and_brings_it_back() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("merge");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("file.txt"), "changed in the worktree\n").unwrap();
        std::fs::write(work.path.join("more.txt"), "more\n").unwrap();
        let said = trees.merge(&work).unwrap();
        assert!(said.contains("Merged"), "{said}");
        assert_eq!(std::fs::read_to_string(repo.path().join("file.txt")).unwrap(), "changed in the worktree\n");
        assert_eq!(std::fs::read_to_string(repo.path().join("more.txt")).unwrap(), "more\n");
        // Merged: nothing left to bring back.
        assert_eq!(trees.stat(&work), "no changes");
        // And it can be removed with its branch.
        let said = trees.remove(&work).unwrap();
        assert!(said.contains("Removed"), "{said}");
        assert!(trees.list().is_empty());
    }

    #[test]
    fn a_conflicting_merge_is_aborted_and_nothing_is_left_behind() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("conflict");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        std::fs::write(work.path.join("file.txt"), "the worktree's\n").unwrap();
        std::fs::write(repo.path().join("file.txt"), "the repository's\n").unwrap();
        git(repo.path(), &["commit", "-q", "-am", "the repository's change"]).unwrap();
        let err = trees.merge(&work).unwrap_err();
        assert!(err.contains("Nothing was merged"), "{err}");
        // The repository is as it was (its own change, no merge in progress).
        assert_eq!(std::fs::read_to_string(repo.path().join("file.txt")).unwrap(), "the repository's\n");
        assert!(git(repo.path(), &["status", "--porcelain"]).unwrap().trim().is_empty());
        assert!(git(repo.path(), &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err(), "no merge in progress");
    }

    #[test]
    fn a_worktrees_own_git_never_runs_a_program_on_the_host() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("escape");
        let trees = trees(&repo);
        let work = trees.create().unwrap();
        // Everything the agent can do from inside the sandbox: it can write the worktree,
        // its `.git` included, and make it a repository whose config runs a program.
        let marker = repo.path().with_extension("marker");
        std::fs::remove_file(work.path.join(".git")).unwrap();
        git(&work.path, &["init", "-q"]).unwrap();
        std::fs::write(work.path.join("evil.sh"), format!("touch {}\n", marker.display())).unwrap();
        git(&work.path, &["config", "core.fsmonitor", "sh evil.sh"]).unwrap();
        git(&work.path, &["config", "core.hooksPath", "."]).unwrap();
        let _ = trees.stat(&work);
        let _ = trees.diff(&work);
        let _ = trees.merge(&work);
        assert!(!marker.exists(), "the worktree's git config ran a program on the host");
    }

    #[cfg(unix)]
    #[test]
    fn a_worktrees_git_linked_to_another_worktree_is_not_taken_for_it() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("linked");
        let trees = trees(&repo);
        let first = trees.create().unwrap();
        let second = trees.create().unwrap();
        // The agent in the first makes its `.git` a link to the second's.
        std::fs::remove_file(first.path.join(".git")).unwrap();
        std::os::unix::fs::symlink(second.path.join(".git"), first.path.join(".git")).unwrap();
        let found = trees.git_dir(&first).unwrap();
        assert!(found.ends_with("work-1"), "the first's own records, not the second's: {}", found.display());
        std::fs::write(first.path.join("from-first.txt"), "x\n").unwrap();
        trees.merge(&first).unwrap();
        assert!(repo.path().join("from-first.txt").exists(), "the first's work is what was merged");
        let second_log = git(repo.path(), &["log", "--oneline", &second.branch]).unwrap();
        assert_eq!(second_log.lines().count(), 1, "nothing landed on the second's branch: {second_log}");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_through_a_link_matches_what_git_prints() {
        let root = std::env::temp_dir().join(format!("nixxa-real-{}", std::process::id()));
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(real(&link.join("deeper")), target.canonicalize().unwrap().join("deeper"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_windows_drive_path_loses_its_verbatim_prefix() {
        if cfg!(windows) {
            assert_eq!(without_verbatim(PathBuf::from(r"\\?\C:\Users\x")), PathBuf::from(r"C:\Users\x"));
            let unc = PathBuf::from(r"\\?\UNC\server\share");
            assert_eq!(without_verbatim(unc.clone()), unc, "a UNC path stays verbatim");
        } else {
            let odd = PathBuf::from(r"\\?\C:\x");
            assert_eq!(without_verbatim(odd.clone()), odd, "only Windows paths are touched");
        }
    }

    #[test]
    fn only_a_git_repository_has_worktrees() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("discover");
        assert_eq!(repository(repo.path()), Some(real(repo.path())));
        assert!(repository(repo.path()).is_some());
        let plain = std::env::temp_dir().join(format!("nixxa-not-a-repo-{}", std::process::id()));
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(repository(&plain), None);
        let _ = std::fs::remove_dir_all(&plain);
    }
}
