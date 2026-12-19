"use client";

import { useEffect, useRef, useState } from "react";

type Tab = { id: string; label: string; note: string; lines: string[] };

const repo = "https://github.com/Sahildhillon0/nixxa-harness";

const tabs: Tab[] = [
  {
    id: "linux",
    label: "Linux",
    note: "The sandbox needs bubblewrap (bwrap).",
    lines: [
      "sudo pacman -S bubblewrap   # Arch",
      "sudo apt install bubblewrap # Debian, Ubuntu",
      "git clone https://github.com/Sahildhillon0/nixxa-harness",
      "cd nixxa-harness",
      "cargo build --workspace",
      "cargo run -p nixxa-harness",
    ],
  },
  {
    id: "macos",
    label: "macOS",
    note: "No sandbox yet: only the This directory workplace is offered.",
    lines: [
      "git clone https://github.com/Sahildhillon0/nixxa-harness",
      "cd nixxa-harness",
      "cargo build --workspace",
      "cargo run -p nixxa-harness",
    ],
  },
  {
    id: "windows",
    label: "Windows",
    note: "No sandbox yet: only the This directory workplace is offered.",
    lines: [
      "git clone https://github.com/Sahildhillon0/nixxa-harness",
      "cd nixxa-harness",
      "cargo build --workspace",
      "cargo run -p nixxa-harness",
    ],
  },
];

const fakeDemo = "cargo run -p nixxa-harness -- --fake";

export default function Install() {
  const [tab, setTab] = useState(tabs[0].id);
  const [copied, setCopied] = useState<string | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const active = tabs.find((t) => t.id === tab) ?? tabs[0];

  useEffect(() => () => {
    if (timer.current) clearTimeout(timer.current);
  }, []);

  const flash = (text: string) => {
    setCopied(text);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => setCopied(null), 1400);
  };

  const fallbackCopy = (text: string) => {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.top = "-1000px";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    }
    ta.remove();
    if (ok) flash(text);
  };

  const copy = async (text: string) => {
    if (navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(text);
        flash(text);
        return;
      } catch {
        /* fall through to execCommand */
      }
    }
    fallbackCopy(text);
  };

  return (
    <section id="install" className="chapter">
      <style>{`
        @media (max-width: 640px) {
          #install .copy-btn { min-height: 44px; min-width: 58px; padding: 0 12px; }
          #install .install-tab { min-height: 44px; padding-inline: 14px; }
        }
      `}</style>
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">11</span>
          <span className="chapter-label">Install</span>
          <p className="chapter-note">
            From source today, with Rust 1.85+ and a terminal. No installer, no package.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">Rust 1.85+ and a terminal.</h2>
            <p className="chapter-lede">
              Built from source for now. On Linux the sandbox needs <code>bwrap</code>; on macOS and Windows
              only the <b>This directory</b> workplace is offered, with no isolation yet. Start with{" "}
              <code>--fake</code> to learn the screens without a key.
            </p>
          </header>

          <div className="install-grid">
            <div className="terminal install-term">
              <div className="terminal-bar">
                <span className="t-dot" />
                <span className="t-dot" />
                <span className="t-dot" />
                <span className="t-title">~/nixxa-harness</span>
              </div>
              <div
                className="install-tabs"
                role="tablist"
                aria-label="Operating system"
                style={{ padding: "10px 16px 0", marginLeft: 0, flexWrap: "wrap" }}
              >
                {tabs.map((t) => (
                  <button
                    key={t.id}
                    role="tab"
                    type="button"
                    aria-selected={tab === t.id}
                    className={`install-tab${tab === t.id ? " is-active" : ""}`}
                    onClick={() => setTab(t.id)}
                  >
                    {t.label}
                  </button>
                ))}
              </div>
              <div className="terminal-body terminal-body-code" role="tabpanel" aria-label={`Install on ${active.label}`}>
                <p className="t-line" style={{ marginBottom: 8 }}>
                  <span className="t-prompt">#</span>
                  <span style={{ color: "var(--muted)", fontSize: 11.5 }}>{active.note}</span>
                </p>
                {active.lines.map((l) => (
                  <div key={l} className="t-line t-cmd" style={{ alignItems: "flex-start" }}>
                    <span className="t-prompt">$</span>
                    <code style={{ flex: "1 1 12ch", minWidth: 0 }}>{l}</code>
                    <button
                      className="copy-btn"
                      type="button"
                      aria-label={`Copy: ${l}`}
                      onClick={() => copy(l)}
                    >
                      {copied === l ? "copied" : "copy"}
                    </button>
                  </div>
                ))}
              </div>
            </div>

            <div className="install-side">
              <div className="panel">
                <h3 className="panel-title">Try it offline first</h3>
                <div className="t-line t-cmd" style={{ marginBottom: 12 }}>
                  <span className="t-prompt">$</span>
                  <code style={{ flex: "1 1 12ch", minWidth: 0 }}>{fakeDemo}</code>
                  <button
                    className="copy-btn"
                    type="button"
                    aria-label={`Copy: ${fakeDemo}`}
                    onClick={() => copy(fakeDemo)}
                    style={{ opacity: 1 }}
                  >
                    {copied === fakeDemo ? "copied" : "copy"}
                  </button>
                </div>
                <p className="panel-note">
                  A scripted agent: no key, no network, nothing saved to history. A safe way to learn the
                  screens.
                </p>
              </div>

              <div className="panel">
                <h3 className="panel-title">Then set up a model</h3>
                <ul className="tight">
                  <li>An Anthropic API key (Claude), validated with a free call and kept in the OS keychain.</li>
                  <li>A local model: LM Studio or Ollama, nothing leaves your machine.</li>
                  <li>Or sign in with OpenRouter or Anthropic in the browser.</li>
                </ul>
              </div>
            </div>
          </div>

          <div className="install-links">
            <a className="btn btn-ghost" href={repo}>
              Repository ↗
            </a>
            <a className="btn btn-ghost" href={`${repo}/blob/main/docs/quick-start.md`}>
              Quick start ↗
            </a>
            <a className="btn btn-ghost" href={`${repo}/blob/main/ARCHITECTURE.md`}>
              Architecture ↗
            </a>
            <a className="btn btn-ghost" href={`${repo}/blob/main/DESIGN.md`}>
              Design ↗
            </a>
          </div>
        </div>
      </div>
    </section>
  );
}
