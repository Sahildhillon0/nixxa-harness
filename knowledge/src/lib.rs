//! `nixxa-knowledge` — connects to external memory and context sources.
//!
//! The contract lives in `nixxa-contracts`. A private MCP client (stdio and streamable HTTP)
//! reaches the servers that sources are built on; CodeGraph and Context7 are the first (Stage 10),
//! claude-mem and Obsidian follow in Stage 11.

mod codegraph;
mod context7;
pub mod fake;
mod mcp;
mod sources;

pub use codegraph::CodeGraph;
pub use context7::Context7;
pub use sources::Sources;
