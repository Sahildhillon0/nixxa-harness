const accountKinds: [string, string, string][] = [
  ["API key", "Anthropic, OpenAI, Gemini, OpenRouter, Mistral, Groq, any OpenAI-compatible endpoint", "Paste the key (masked); validated with a cheap test call"],
  ["Sign-in", "OpenRouter; Anthropic (Claude subscription or Console)", "Browser login, refreshed and revoked for you"],
  ["Local", "LM Studio, Ollama, llama.cpp server", "Base URL, no secret"],
  ["Cloud", "Claude on Bedrock; Gemini or Claude on Vertex AI; OpenAI or Claude on Azure / Foundry", "Your AWS profile, gcloud config or Entra tenant"],
  ["Environment", "ANTHROPIC_API_KEY, GEMINI_API_KEY, OPENAI_API_KEY, MISTRAL_API_KEY, GROQ_API_KEY, CONTEXT7_API_KEY", "Picked up as a read-only account"],
];

const switchKeys: [string, string][] = [
  ["enter", "Switch the open session to this account, even another provider. The conversation goes on"],
  ["d", "Make it the default"],
  ["p", "Pin it to the current directory"],
  ["r", "Rename"],
  ["x", "Remove"],
  ["a", "Add an account"],
];

export default function Accounts() {
  return (
    <section id="accounts" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">06</span>
            <span className="chapter-label">Accounts &amp; providers</span>
            <p className="chapter-note">Every provider, key and pin goes through one place.</p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">Bring any account you have.</h2>
              <p className="chapter-lede">
                Every provider and every integration key goes through one place, and you can keep several accounts
                per provider (work and personal) and switch between them inside a session. Nixxa starts with the
                account you set up last and remembers it across restarts.
              </p>
            </div>

            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>Kind</th>
                    <th>Examples</th>
                    <th>How you add it</th>
                  </tr>
                </thead>
                <tbody>
                  {accountKinds.map((r) => (
                    <tr key={r[0]}>
                      <td className="td-strong">{r[0]}</td>
                      <td>{r[1]}</td>
                      <td>{r[2]}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            <div className="two-col">
              <div className="panel">
                <h3 className="panel-title">The account switcher (/connect)</h3>
                <p className="panel-note">
                  <code>/connect</code> lists every account with its model and what it has used across sessions;{" "}
                  <code>/model</code> picks the model alone.
                </p>
                <div className="keys">
                  {switchKeys.map(([k, v]) => (
                    <div key={k} className="key-row">
                      <kbd>{k}</kbd>
                      <span>{v}</span>
                    </div>
                  ))}
                </div>
              </div>

              <div className="panel">
                <h3 className="panel-title">Keys live in the OS keychain</h3>
                <p className="panel-note">
                  Secret Service on Linux, Keychain on macOS, Credential Manager on Windows. Never in a config
                  file, the logs, the sandbox or the model&apos;s context. Only the last four characters are ever
                  shown.
                </p>
                <p className="panel-note">
                  Pins are kept in Nixxa&apos;s data folder, never in the project, so nothing the agent writes can
                  choose who pays. A cost Nixxa can&apos;t know shows as <code>+?</code>, never as zero.
                </p>
              </div>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
