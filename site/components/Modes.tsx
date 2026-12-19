"use client";

import { useState } from "react";
import { keyMap, modes } from "@/lib/modes";

const tags: Record<string, string[]> = {
  Ask: ["prompt per action", "y allows", "esc refuses"],
  Plan: ["read-only", "one plan, one approval", "stale step stops the run"],
  Auto: ["default everywhere", "still asks for secrets", "still asks for AGENTS.md"],
  LOCKED: ["talk and read only", "writes denied", "no prompt"],
};

export default function Modes() {
  const [active, setActive] = useState(2); // Auto, the default
  const m = modes[active];

  return (
    <section id="modes" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">03</span>
            <span className="chapter-label">Modes & approvals</span>
            <p className="chapter-note">The mode decides when Nixxa asks before the agent acts.</p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">You decide when it asks.</h2>
              <p className="chapter-lede">
                Every session starts in <b>Auto</b>, and the status line always shows the current mode.
              </p>
            </div>

            <div className="mode-select" role="tablist" aria-label="Agent modes">
              {modes.map((mode, i) => (
                <button
                  key={mode.name}
                  role="tab"
                  aria-selected={active === i}
                  className={`mode-opt${active === i ? " is-active" : ""}`}
                  onClick={() => setActive(i)}
                >
                  {mode.name}
                </button>
              ))}
            </div>

            <div className="mode-panel" role="tabpanel" aria-label={`${m.name} mode`}>
              <span className="mode-name">{m.name}</span>
              <p className="mode-body">{m.body}</p>
              <div className="mode-tags">
                <span className="chip-label">switch</span>
                <span className="chip">{m.key === "default" ? "the default" : m.key}</span>
                {tags[m.name].map((t) => (
                  <span key={t} className="chip">
                    {t}
                  </span>
                ))}
              </div>
            </div>

            <div className="two-col">
              <div className="panel">
                <h3 className="panel-title">What still asks in Auto</h3>
                <ul className="tight">
                  <li>Reading .env and similar secret files.</li>
                  <li>Commands your policy lists under ask_commands.</li>
                  <li>Every action while your policy has a problem (bad TOML, unknown key, unclosed block).</li>
                  <li>Changes the agent made to AGENTS.md, until you accept them in ctrl+p.</li>
                </ul>
              </div>
              <div className="panel">
                <h3 className="panel-title">What never asks, it&apos;s refused</h3>
                <ul className="tight">
                  <li>Edits under a protect path, mounted read-only in the sandbox.</li>
                  <li>Tools and sources blocked by deny_tools or never_send.</li>
                  <li>Anything in LOCKED mode that writes or runs.</li>
                </ul>
              </div>
            </div>

            <div className="panel" style={{ marginTop: 14 }}>
              <h3 className="panel-title">Keys a newcomer needs</h3>
              <div className="keys">
                {keyMap.map(([k, v]) => (
                  <div key={k} className="key-row">
                    <kbd>{k}</kbd>
                    <span>{v}</span>
                  </div>
                ))}
              </div>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
