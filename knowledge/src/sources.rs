//! Several knowledge sets behind the one contract: what each lists is listed together, and a
//! call, a record or an index goes to the set that owns the source it names.

use std::sync::Arc;

use async_trait::async_trait;
use nixxa_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Primer, SourceId, SourceInfo, ToolSpec,
    WorkspaceInfo,
};

/// Knowledge sets used as one.
pub struct Sources {
    parts: Vec<Arc<dyn Knowledge>>,
}

impl Sources {
    /// The sets, in the order their sources are listed.
    #[must_use]
    pub fn new(parts: Vec<Arc<dyn Knowledge>>) -> Self {
        Self { parts }
    }

    async fn owner(&self, source: &SourceId) -> Result<&dyn Knowledge, KnowledgeError> {
        for part in &self.parts {
            if part.sources().await.iter().any(|known| known.id == *source) {
                return Ok(part.as_ref());
            }
        }
        Err(KnowledgeError::SourceUnavailable(source.clone()))
    }
}

#[async_trait]
impl Knowledge for Sources {
    async fn sources(&self) -> Vec<SourceInfo> {
        let mut all = Vec::new();
        for part in &self.parts {
            all.extend(part.sources().await);
        }
        all
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut all = Vec::new();
        for part in &self.parts {
            all.extend(part.tools().await);
        }
        all
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        let mut sections = Vec::new();
        for part in &self.parts {
            sections.extend(part.primer(workspace).await?.sections);
        }
        Ok(Primer { sections })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        self.owner(source).await?.call(id, source, tool, args).await
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        self.owner(source).await?.record(id, source, entry).await
    }

    async fn index(&self, source: &SourceId, workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        self.owner(source).await?.index(source, workspace).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use nixxa_contracts::conformance::knowledge::run;
    use serde_json::json;

    use super::*;
    use crate::{CodeGraph, fake::FakeKnowledge};

    fn both() -> Sources {
        let nowhere = std::env::temp_dir().join("nixxa-sources-no-workspace");
        Sources::new(vec![Arc::new(FakeKnowledge), Arc::new(CodeGraph::discover(nowhere))])
    }

    fn workspace() -> WorkspaceInfo {
        WorkspaceInfo { name: "w".into(), root: PathBuf::from("/nowhere") }
    }

    #[tokio::test]
    async fn the_sets_conform_together() {
        run(&both()).await;
    }

    #[tokio::test]
    async fn every_set_is_listed_in_order() {
        let ids: Vec<String> = both().sources().await.iter().map(|source| source.id.to_string()).collect();
        assert_eq!(ids, ["notes", "vault", "codegraph"]);
    }

    #[tokio::test]
    async fn a_call_and_an_index_go_to_the_set_that_owns_the_source() {
        let sources = both();
        let seen = sources.call(ActionId::new("a1"), &SourceId::new("notes"), "search", json!({})).await.unwrap();
        assert_eq!(seen.action_id, ActionId::new("a1"));
        let notes = sources.index(&SourceId::new("notes"), &workspace()).await.unwrap_err();
        assert!(matches!(notes, KnowledgeError::Unsupported(_)), "the fake's answer: {notes:?}");
        let graph = sources.index(&SourceId::new("codegraph"), &workspace()).await.unwrap_err();
        assert!(
            matches!(&graph, KnowledgeError::Other(why) if why.contains("codegraph")),
            "CodeGraph's answer: {graph:?}"
        );
    }

    #[tokio::test]
    async fn a_source_nobody_owns_is_unavailable() {
        let ghost = SourceId::new("ghost");
        let err = both().call(ActionId::new("a1"), &ghost, "x", json!({})).await.unwrap_err();
        assert_eq!(err, KnowledgeError::SourceUnavailable(ghost));
    }
}
