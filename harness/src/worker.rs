//! Worker places (D-201): where a subagent that may edit works. Each worker gets a git
//! worktree of the lead's repository on its own `nixxa/worker-N` branch, under the data
//! directory, and a place rooted there like the lead's - sandboxed when the lead is, on the
//! host when it isn't - the same machinery a worktree tab uses ([`crate::worktree`],
//! [`crate::workplace`]). The lead reviews and merges the branch like any worktree (`ctrl-r`,
//! [`crate::worktree_view`]).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use nixxa_contracts::{WorkerError, WorkerPlace, Workers, WorkspaceInfo};

use crate::place::Place;
use crate::workplace::Workplace;
use crate::worktree::Worktrees;

/// How long a worker's sandbox gets to answer before the worker fails to start.
const SANDBOX_START: Duration = Duration::from_secs(30);

/// The harness's [`Workers`]: worktrees and sandboxes of the lead's workspace (D-201).
#[derive(Debug)]
pub(crate) struct WorkerPlaces {
    /// The lead's workspace: each worker's worktree branches from it and keeps its name.
    base: WorkspaceInfo,
    /// Its repository's worktrees under the data directory; none when it isn't a git
    /// repository or there is no data directory.
    trees: Option<Worktrees>,
    /// Held while a worker picks and takes its branch name, so two workers started together
    /// never race for the same `nixxa/worker-N`.
    making: Arc<Mutex<()>>,
    /// Whether the lead is isolated: a worker is then sandboxed too, and one working beside the
    /// user's files without isolation gives its workers no sandbox either.
    sandboxed: bool,
    /// The in-memory sandbox, for tests that need no real isolation.
    #[cfg(test)]
    fake: bool,
}

impl WorkerPlaces {
    /// The workers of a session launched in `base`, isolated as the lead is.
    pub(crate) fn discover(base: &WorkspaceInfo, sandboxed: bool) -> Self {
        Self {
            base: base.clone(),
            trees: Worktrees::discover(&base.root),
            making: Arc::default(),
            sandboxed,
            #[cfg(test)]
            fake: false,
        }
    }

    /// The same with chosen worktrees and the in-memory sandbox, for tests.
    #[cfg(test)]
    fn for_tests(base: &WorkspaceInfo, trees: Option<Worktrees>) -> Self {
        Self { base: base.clone(), trees, making: Arc::default(), sandboxed: true, fake: true }
    }

    /// The place one worker works in: the lead's kind of place, rooted at the worker's worktree.
    fn place(&self) -> Place {
        if self.sandboxed { Place::SandboxHere } else { Place::Here }
    }
}

#[async_trait]
impl Workers for WorkerPlaces {
    async fn worker(&self) -> Result<WorkerPlace, WorkerError> {
        let Some(trees) = self.trees.clone() else {
            return Err(WorkerError(format!(
                "{} isn't a git repository (or there is no data directory), so a worker can't have a worktree of its own",
                self.base.root.display()
            )));
        };
        let base = self.base.clone();
        let making = Arc::clone(&self.making);
        // The lead's kind of place: sandboxed when it is, beside the files when it isn't.
        let self_place = self.place();
        #[cfg(test)]
        let fake = self.fake;
        let (worktree, place) = tokio::task::spawn_blocking(move || {
            // The branch name is picked by looking, then taken: one worker at a time.
            let _one = making.lock().unwrap_or_else(PoisonError::into_inner);
            let worktree = trees.create_named("worker").map_err(WorkerError)?;
            let workspace = WorkspaceInfo { name: base.name, root: worktree.path.clone() };
            #[cfg(test)]
            if fake {
                return Ok::<_, WorkerError>((
                    worktree,
                    WorkerPlace { sandbox: Arc::new(nixxa_sandbox::fake::FakeSandbox::default()), workspace },
                ));
            }
            let place = match Workplace::new(self_place, &workspace) {
                Ok(place) => place,
                Err(why) => {
                    // A worktree is no use without its sandbox: take it and its branch back.
                    let _ = trees.remove(&worktree);
                    return Err(WorkerError(why));
                }
            };
            Ok((worktree, WorkerPlace { sandbox: place.sandbox, workspace }))
        })
        .await
        .map_err(|err| WorkerError(format!("making a worker place failed: {err}")))??;
        let healthy = match tokio::time::timeout(SANDBOX_START, place.sandbox.health()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(WorkerError(format!("the worker's sandbox did not start: {err}"))),
            Err(_) => Err(WorkerError("the worker's sandbox did not answer in time".into())),
        };
        match healthy {
            Ok(()) => Ok(place),
            Err(err) => {
                // No sandbox, no worker: the worktree and its branch go too, never left behind.
                if let Some(trees) = self.trees.clone() {
                    let _ = tokio::task::spawn_blocking(move || trees.remove(&worktree)).await;
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;

    /// A throwaway git repository with one commit, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nixxa-worker-{name}-{}", std::process::id()));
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
                run_git(repo.path(), args);
            }
            std::fs::write(repo.path().join("file.txt"), "one\n").unwrap();
            run_git(repo.path(), &["add", "-A"]);
            run_git(repo.path(), &["commit", "-q", "-m", "first"]);
            repo
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// Where this test repository's worktrees go (a sibling, as in Nixxa).
        fn worktrees_dir(&self) -> PathBuf {
            self.0.with_extension("worktrees")
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_dir_all(self.worktrees_dir());
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(dir).args(args).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn git_available() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    #[tokio::test]
    async fn two_workers_get_two_worktrees_on_their_own_branches() {
        if !git_available() {
            eprintln!("SKIPPED: git is not installed");
            return;
        }
        let repo = Repo::new("two");
        let base = crate::wiring::workspace(repo.path());
        let trees = Worktrees::at(repo.path().to_path_buf(), repo.worktrees_dir());
        let workers = WorkerPlaces::for_tests(&base, Some(trees.clone()));

        let first = workers.worker().await.expect("the first worker");
        let second = workers.worker().await.expect("the second worker");

        let made = trees.list();
        let branches: Vec<&str> = made.iter().map(|worktree| worktree.branch.as_str()).collect();
        assert_eq!(branches, ["nixxa/worker-1", "nixxa/worker-2"]);
        assert_eq!(first.workspace.root, made[0].path);
        assert_eq!(second.workspace.root, made[1].path);
        assert_ne!(first.workspace.root, second.workspace.root);
        // The worker's root is the worktree under the worktrees directory, both as git and the
        // harness print them (canonical: a runner's temp folder is a link on macOS, a short
        // name on Windows).
        let under = crate::worktree::real(&repo.worktrees_dir());
        assert!(
            first.workspace.root.starts_with(&under),
            "{} is not under {}",
            first.workspace.root.display(),
            under.display()
        );
        assert_eq!(first.workspace.name, base.name, "the worker keeps the project's name");
        // The place is a sandbox: in this test the harness's in-memory one.
        assert_eq!(first.sandbox.capabilities().backend, "fake");
        assert_eq!(second.sandbox.capabilities().backend, "fake");
    }

    #[tokio::test]
    async fn a_workspace_that_is_not_a_repository_is_an_error_not_a_panic() {
        let dir = std::env::temp_dir().join(format!("nixxa-worker-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let workers = WorkerPlaces::discover(&crate::wiring::workspace(&dir), true);
        assert_eq!(workers.place(), Place::SandboxHere, "an isolated lead gives isolated workers");
        assert_eq!(
            WorkerPlaces::discover(&crate::wiring::workspace(&dir), false).place(),
            Place::Here,
            "and a lead beside the files gives workers beside them"
        );
        let err = workers.worker().await.expect_err("no worktree without a repository");
        assert!(err.to_string().contains("git repository"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
