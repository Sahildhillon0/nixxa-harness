import { stages } from "@/lib/stages";

export default function Roadmap() {
  const done = stages.filter((s) => s.status === "done").length;
  const pct = Math.round((done / stages.length) * 100);

  return (
    <section id="roadmap" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">10</span>
          <span className="chapter-label">Roadmap</span>
          <p className="chapter-note">
            Every stage has explicit exit criteria, and a stage is only done when something runs.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">Built in stages, each one runs.</h2>
            <p className="chapter-lede">
              {done} of {stages.length} stages are done, with explicit exit criteria for every one.
            </p>
          </header>

          <div className="roadmap-top">
            <div className="progress-num">
              {done}
              <span> / {stages.length}</span>
            </div>
            <div className="progress">
              <div
                className="progress-bar"
                role="progressbar"
                aria-valuenow={done}
                aria-valuemin={0}
                aria-valuemax={stages.length}
                aria-label="Stages done"
              >
                <span className="progress-fill" style={{ width: `${pct}%` }} />
              </div>
              <span className="progress-label">
                {pct}% · {stages.length - done} stages open
              </span>
            </div>
          </div>

          <ol className="spine">
            {stages.map((s) => (
              <li key={s.n} className={`stage is-${s.status.replace(" ", "-")}`}>
                <span className="stage-n">{String(s.n).padStart(2, "0")}</span>
                <div className="stage-main">
                  <div className="stage-top">
                    <h3>{s.name}</h3>
                    <span className="stage-status">{s.status}</span>
                  </div>
                  <p>{s.delivers}</p>
                </div>
              </li>
            ))}
          </ol>
        </div>
      </div>
    </section>
  );
}
