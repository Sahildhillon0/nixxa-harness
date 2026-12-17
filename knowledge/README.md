# knowledge — connects

Gives the agent access to memory and context that lives outside Nixxa, and writes back to it.
Runs on the host; never inside, or reachable from, the sandbox.

| | |
|---|---|
| **Owns** | One adapter per source (`codegraph/`, `context7/`, `claude_mem/`, `obsidian/`, `skills/` and `user_mcp/` are live), `sources.rs` which uses several sets as one, a private MCP client (`mcp/`: stdio + HTTP), cross-OS discovery (`paths.rs`), health checks, result shaping |
| **Does not own** | Deciding when to query or write (controller, harness), Nixxa's own transcripts (db), reading config (harness) |
| **Contract** | Implements `Knowledge` |
| **Depends on** | `contracts` only (gets `Credentials` and its config from the harness) |
| **Comes alive** | Fake in Stage 2; CodeGraph + Context7 in Stage 10; Obsidian + claude-mem in Stage 11; user MCP servers and skills in Stage 12 |

| Source | Default | Found via (Linux / macOS / Windows) |
|---|---|---|
| claude-mem | on | `~/.claude-mem` / same / `%USERPROFILE%\.claude-mem` (or `CLAUDE_MEM_DATA_DIR`); the worker's address from `settings.json` or `CLAUDE_MEM_WORKER_URL` / `_HOST` / `_PORT` |
| Obsidian vault | on | Obsidian's `obsidian.json` in `~/.config/obsidian` (+ Flatpak/Snap) / `~/Library/Application Support/obsidian` / `%APPDATA%\obsidian`; the open vault, else the most recently used |
| Skills | on | `<config dir>/nixxa/skills`, `<workspace>/.nixxa/skills` and `.claude/skills`: folders with a `SKILL.md` |
| User MCP servers | on, if configured | `config.toml` `[mcp.<name>]`: a `command` (stdio, host) or a `url` (HTTP) |
| CodeGraph | on, if the workspace has `.codegraph/` | executable on `PATH` |
| Context7 | on | remote MCP endpoint (optional API key: the `context7` account, or `CONTEXT7_API_KEY`) |

See [ARCHITECTURE.md § 5](../ARCHITECTURE.md#5-integrations-the-knowledge-module). Every source is live as of Stage 12. One more is planned for Stage 16 (D-162): agent memory, the agent's own notes as layered git repositories; it is not built yet. A user MCP server runs on the host, or inside the sandbox when it is set to `run = "sandbox"` (D-147, through `Sandbox::start_service`); `Sources` holds the set the `ctrl-k` panel turns sources on and off in (D-148).
