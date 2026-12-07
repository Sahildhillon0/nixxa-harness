//! `nixxa-knowledge` — connects to external memory and context sources.
//!
//! The contract lives in `nixxa-contracts`. A private MCP client (stdio and streamable HTTP)
//! reaches the servers that sources are built on; CodeGraph is the first (Stage 10), claude-mem
//! and Obsidian follow in Stage 11.

pub mod fake;
#[allow(dead_code, unused_imports)]
mod mcp;
