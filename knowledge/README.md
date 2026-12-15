# knowledge — connects

Gives the agent access to memory and context that lives outside Nixxa, and writes back to it.
Runs on the host; never inside, or reachable from, the sandbox.

| | |
|---|---|
| **Owns** | One adapter per source (`codegraph/`, `context7/`, `claude_mem/` and `obsidian/` are live), `sources.rs` which uses several sets as one, a private MCP client (`mcp/`: stdio + HTTP), cross-OS discovery (`paths.rs`), health checks, result shaping |
| **Does not own** | Deciding when to query or write (controller, harness), Nixxa's own transcripts (db) |
| **Contract** | Implements `Knowledge` |
| **Depends on** | `contracts` only (gets `Credentials` from the harness) |
| **Comes alive** | Fake in Stage 2; CodeGraph + Context7 in Stage 10; Obsidian + claude-mem in Stage 11; user MCP servers and skills in Stage 12 |

| Source | Default | Found via (Linux / macOS / Windows) |
|---|---|---|
| claude-mem | on | `~/.claude-mem` / same / `%USERPROFILE%\.claude-mem` (or `CLAUDE_MEM_DATA_DIR`); the worker's address from `settings.json` or `CLAUDE_MEM_WORKER_URL` / `_HOST` / `_PORT` |
| Obsidian vault | on | Obsidian's `obsidian.json` in `~/.config/obsidian` (+ Flatpak/Snap) / `~/Library/Application Support/obsidian` / `%APPDATA%\obsidian`; the open vault, else the most recently used |
| CodeGraph | on, if the workspace has `.codegraph/` | executable on `PATH` |
| Context7 | on | remote MCP endpoint (optional API key: the `context7` account, or `CONTEXT7_API_KEY`) |

See [ARCHITECTURE.md § 5](../ARCHITECTURE.md#5-integrations-the-knowledge-module). The MCP client, CodeGraph, Context7, claude-mem and the Obsidian vault are live (Stage 10 and Stage 11).
