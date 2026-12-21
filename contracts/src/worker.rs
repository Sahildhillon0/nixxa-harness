//! The [`Workers`] contract: where a subagent works.

use std::sync::Arc;

use async_trait::async_trait;

use crate::{Sandbox, WorkspaceInfo};

/// A place for one worker: its own sandbox and the workspace it sees. In the harness it is a
/// git worktree on a `nixxa/worker-N` branch, sandboxed, with the same project policy.
pub struct WorkerPlace {
    /// The sandbox the worker acts in.
    pub sandbox: Arc<dyn Sandbox>,
    /// The workspace rooted there: the same project, another checkout.
    pub workspace: WorkspaceInfo,
}

impl std::fmt::Debug for WorkerPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerPlace").field("workspace", &self.workspace).field("sandbox", &"…").finish_non_exhaustive()
    }
}

/// Makes places for subagents (D-201). The controller asks for one per worker; the harness is
/// the only implementation, since it owns worktrees and sandboxes.
#[async_trait]
pub trait Workers: Send + Sync + std::fmt::Debug {
    /// A fresh place for one worker, or why there is none (a full disk, a workspace that isn't
    /// a git repository, a sandbox that won't start).
    async fn worker(&self) -> Result<WorkerPlace, WorkerError>;
}

/// Why a worker couldn't start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkerError(pub String);
