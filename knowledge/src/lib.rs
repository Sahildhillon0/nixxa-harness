//! `nixxa-knowledge` — connects to external memory and context sources.
//!
//! The contract lives in `nixxa-contracts`. A private MCP client (stdio and streamable HTTP)
//! reaches the servers that sources are built on; CodeGraph and Context7 were the first (Stage
//! 10), and claude-mem and the Obsidian vault followed in Stage 11.

mod claude_mem;
mod codegraph;
mod context7;
pub mod fake;
mod mcp;
mod obsidian;
mod paths;
mod sources;

pub use claude_mem::ClaudeMem;
pub use codegraph::CodeGraph;
pub use context7::Context7;
pub use obsidian::Obsidian;
pub use sources::Sources;
