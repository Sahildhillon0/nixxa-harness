"use client";

import { useState } from "react";
import { modules } from "@/lib/modules";

export default function Modules() {
  const [active, setActive] = useState(2); // controller selected by default
  const current = modules[active];

  return (
    <section id="modules" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">01</span>
            <span className="chapter-label">Architecture</span>
            <p className="chapter-note">
              One cargo workspace, one crate per module, one shared contract between them.
            </p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">
                Eight modules.
                <br />
                One contract.
              </h2>
              <p className="chapter-lede">
                Want a new LLM provider? Touch <code>brain/</code>. Postgres instead of SQLite?{" "}
                <code>db/</code>. Notion instead of Obsidian? <code>knowledge/</code>. Nothing else moves.
              </p>
            </div>

            <div className="explorer">
              <div className="explorer-list" role="tablist" aria-label="Modules" aria-orientation="vertical">
                {modules.map((m, i) => (
                  <button
                    key={m.folder}
                    role="tab"
                    id={`mod-tab-${m.folder}`}
                    aria-selected={active === i}
                    aria-controls="mod-detail"
                    className={`explorer-item${active === i ? " is-active" : ""}`}
                    onClick={() => setActive(i)}
                  >
                    <span className="explorer-index">{String(i + 1).padStart(2, "0")}</span>
                    <span className="explorer-name">{m.name}</span>
                    <span className="explorer-job">{m.job}</span>
                  </button>
                ))}
              </div>

              <div
                className="explorer-detail"
                id="mod-detail"
                role="tabpanel"
                aria-labelledby={`mod-tab-${current.folder}`}
              >
                <span className="explorer-path">{current.folder}/ · knows: {current.knows}</span>
                <h3 className="explorer-title">{current.name}</h3>
                <p className="explorer-text">{current.detail}</p>
                <div className="explorer-knows">
                  <span className="chip-label">depends on</span>
                  <span className="chip">
                    {current.knows === "nothing"
                      ? "nothing"
                      : current.knows.startsWith("everything")
                        ? "every module (wiring only)"
                        : "contracts"}
                  </span>
                </div>
              </div>
            </div>

            <div className="pipeline" aria-label="How one action flows through the modules">
              <span className="pipeline-node">you</span>
              <span className="pipeline-arrow">→</span>
              <span className="pipeline-node is-accent">controller</span>
              <span className="pipeline-arrow">→</span>
              <span className="pipeline-node">brain</span>
              <span className="pipeline-arrow">→</span>
              <span className="pipeline-node is-accent">policy</span>
              <span className="pipeline-arrow">→</span>
              <div className="pipeline-fan">
                <span className="pipeline-node">sandbox</span>
                <span className="pipeline-node">knowledge</span>
              </div>
              <span className="pipeline-arrow">→</span>
              <span className="pipeline-node">db</span>
              <span className="pipeline-arrow">→</span>
              <span className="pipeline-node">you</span>
              <span className="pipeline-caption">one action, start to finish · each hop only through contracts</span>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
