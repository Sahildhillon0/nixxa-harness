//! Plan mode types: a plan the agent proposes and the user approves as a whole.

use serde::{Deserialize, Serialize};

use crate::Edit;

/// A stable id for one step of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanStepId(pub String);

impl PlanStepId {
    /// Wraps a string.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl std::fmt::Display for PlanStepId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One step of a plan: either a patch (shown as its diff) or a command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanStep {
    /// Apply a patch against a file's hash.
    Patch {
        /// Stable id.
        id: String,
        /// Workspace-relative path.
        path: String,
        /// Edits, applied in order.
        edits: Vec<Edit>,
        /// The file's hash as the agent last saw it.
        expected_hash: String,
        /// What the step expects to happen.
        expect: Option<String>,
        /// Names of checks that will run for it (PR B).
        checks: Vec<String>,
    },
    /// Run a command.
    Exec {
        /// Stable id.
        id: String,
        /// The command line.
        command: String,
        /// Working directory, workspace-relative.
        cwd: Option<String>,
        /// Requested time limit.
        timeout_ms: Option<u64>,
        /// What the step expects to happen.
        expect: Option<String>,
        /// Names of checks that will run for it (PR B).
        checks: Vec<String>,
        /// Whether a non-zero exit is expected and must not stop the run.
        #[serde(default)]
        expect_failure: bool,
    },
}

impl PlanStep {
    /// The stable id.
    pub fn id(&self) -> &str {
        match self {
            Self::Patch { id, .. } | Self::Exec { id, .. } => id,
        }
    }
}

/// A plan: a summary and ordered steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Short summary.
    pub summary: String,
    /// Ordered steps.
    pub steps: Vec<PlanStep>,
}

/// What approving a plan returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum PlanVerdict {
    /// Approved as proposed.
    Approved(Plan),
    /// Rejected outright.
    Rejected,
    /// Feedback asking for a new plan.
    Feedback(String),
}
