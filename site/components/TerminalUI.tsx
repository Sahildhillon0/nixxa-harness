const transcript: { kind: "user" | "act" | "ok" | "think"; text: string; meta?: string }[] = [
  { kind: "user", text: "Fix the failing test in db/ and run the suite" },
  { kind: "think", text: "reading the failing test first…" },
  { kind: "act", text: "Read db/src/store.rs", meta: "Replay" },
  { kind: "act", text: "Patch db/src/store.rs", meta: "Ask → y" },
  { kind: "ok", text: "Ran cargo test -p nixxa-db", meta: "3.2s" },
  { kind: "think", text: "one test still red: the wal path. patching again…" },
  { kind: "act", text: "Patch db/src/store.rs", meta: "Auto" },
  { kind: "ok", text: "Ran cargo test -p nixxa-db", meta: "2.8s · all green" },
];

const statusBar = ["sandbox ● isolated", "auto", "anthropic · claude-sonnet-5-5", "sources 4", "budget 40 steps"];

const netKeys = [
  ["1 · 2 · 3", "off, allow, open (press twice for open)"],
  ["space", "toggle a preset in Allow: crates.io, npm, PyPI, GitHub"],
  ["a · d", "add a host, remove one"],
];

const historyKeys = [
  ["nixxa --continue", "resume the latest conversation in this directory"],
  ["ctrl-s", "list every session; type to search, enter to resume"],
  ["ctrl-v", "replay a stored session read-only"],
];

export default function TerminalUI() {
  return (
    <section id="terminal" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">08</span>
          <span className="chapter-label">The interface</span>
          <p className="chapter-note">
            One column, one status line. Everything the agent does is a line you can read, and every line keeps its
            meta on the right.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">One column, like a conversation with a colleague.</h2>
            <p className="chapter-lede">
              The transcript with each action as a one-line entry, the message box, and one status line with the
              isolation, the mode, the account and model, the sources and the budget.
            </p>
          </header>

          <div
            className="terminal"
            role="img"
            aria-label="Mock of Nixxa's terminal interface: a transcript of actions with a status bar"
          >
            <div className="terminal-bar">
              <span className="t-dot" />
              <span className="t-dot" />
              <span className="t-dot" />
              <span className="t-title">nixxa · ~/projects/nixxa-harness</span>
            </div>

            <div className="terminal-body">
              {transcript.map((l, i) => (
                <div key={i} className={`t-line t-${l.kind}`}>
                  {l.kind === "user" && <span className="t-prompt">›</span>}
                  {l.kind === "act" && <span className="t-mark">▸</span>}
                  {l.kind === "ok" && <span className="t-mark t-mark-ok">✓</span>}
                  {l.kind === "think" && <span className="t-mark">…</span>}
                  <span className="t-text">{l.text}</span>
                  {l.meta && <span className="t-meta">{l.meta}</span>}
                </div>
              ))}
              <div className="t-line t-input">
                <span className="t-prompt">›</span>
                <span className="t-caret" />
              </div>
            </div>

            <div className="terminal-status">
              {statusBar.map((s) => (
                <span key={s}>{s}</span>
              ))}
            </div>
          </div>

          <div className="two-col">
            <div className="panel">
              <h3 className="panel-title">Network control (ctrl+n)</h3>
              <div className="keys">
                {netKeys.map(([k, v]) => (
                  <div key={k} className="key-row">
                    <kbd>{k}</kbd>
                    <span>{v}</span>
                  </div>
                ))}
              </div>
              <p className="panel-note">
                The panel lists recent requests, allowed and blocked; the status bar shows <code>net: off</code>,{" "}
                <code>net: N domains</code> or <code>net: OPEN</code>.
              </p>
            </div>

            <div className="panel">
              <h3 className="panel-title">Your history, in SQLite</h3>
              <div className="keys">
                {historyKeys.map(([k, v]) => (
                  <div key={k} className="key-row">
                    <kbd>{k}</kbd>
                    <span>{v}</span>
                  </div>
                ))}
              </div>
              <p className="panel-note">
                A resumed session runs where you choose; the agent is told the workspace may have changed.
              </p>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
