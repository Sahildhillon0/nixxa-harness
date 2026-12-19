const knowledge: [string, string, string, string][] = [
  ["claude-mem", "Long-term memory shared with Claude Code: past observations, timelines, session summaries; Nixxa sessions written back", "claude-mem's local worker + MCP search server", "11"],
  ["Obsidian vault", "Your notes as context: search, read, follow [[links]]; a session note written at the end", "Directly on the vault's Markdown; Obsidian doesn't need to be running", "11"],
  ["CodeGraph", "Semantic code navigation: symbols, source, call paths", "CodeGraph MCP server / CLI, only when a .codegraph/ index exists", "10"],
  ["Context7", "Current, version-specific library documentation", "Context7 MCP server", "10"],
  ["Agent memory", "The agent's own notes between sessions, as layered git repositories (user and project)", "Plain Markdown in git repos outside your workspace", "16"],
  ["Your MCP servers", "Anything you add under [mcp.<name>] in config", "Host-side, or inside the sandbox for stdio servers", "12"],
  ["Skills & slash commands", "SKILL.md folders and Markdown command templates, per user or project", "Files you write", "12"],
];

export default function Integrations() {
  return (
    <section id="integrations" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">07</span>
            <span className="chapter-label">Knowledge</span>
            <p className="chapter-note">Notes, code and memory, read where they already live.</p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">It knows your notes, your code, your memory.</h2>
              <p className="chapter-lede">
                Built-in sources are auto-detected across operating systems. If one is missing, Nixxa says so in the
                status bar and carries on. <code>ctrl+k</code> is the knowledge panel: each source&apos;s status,
                where it lives, and on/off for the session.
              </p>
            </div>

            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>Source</th>
                    <th>What the agent gets</th>
                    <th>How Nixxa reaches it</th>
                    <th>Stage</th>
                  </tr>
                </thead>
                <tbody>
                  {knowledge.map((r) => (
                    <tr key={r[0]}>
                      <td className="td-strong">{r[0]}</td>
                      <td>{r[1]}</td>
                      <td>{r[2]}</td>
                      <td className="td-mono">{r[3]}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            <div className="panel memory-panel">
              <h3 className="panel-title">Agent memory, auditable by design</h3>
              <p className="panel-note">
                Notes live in two git repositories outside your workspace: yours (every session, every project) and
                this project&apos;s. Every write is one commit whose message is the agent&apos;s own reason, secrets
                are scrubbed first, and the sandbox can&apos;t read it. Undo any change with{" "}
                <code>git revert</code>, or turn a layer off with <code>space</code> in <code>ctrl+k</code>.
              </p>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
