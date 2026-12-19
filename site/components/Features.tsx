import { features } from "@/lib/features";

export default function Features() {
  return (
    <section id="features" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">02</span>
            <span className="chapter-label">What it does</span>
            <p className="chapter-note">
              Built in stages, each ending with something that runs. These are the ones that shape your day.
            </p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">
                Every part earned
                <br />
                by a stage that runs.
              </h2>
            </div>

            <div className="feature-list">
              {features.map((f, i) => (
                <article key={f.id} className="feature">
                  <div className="feature-index">
                    <span>{String(i + 1).padStart(2, "0")}</span>
                    <span className="feature-stage">{f.stage}</span>
                  </div>
                  <div className="feature-body">
                    <h3>{f.title}</h3>
                    <p>{f.summary}</p>
                    <ul className="feature-points">
                      {f.points.map((p) => (
                        <li key={p}>{p}</li>
                      ))}
                    </ul>
                  </div>
                </article>
              ))}
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
