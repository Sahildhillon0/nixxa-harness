import HeroCanvas from "./HeroCanvas";

export default function Hero() {
  return (
    <header className="hero">
      <div className="wrap hero-grid">
        <div className="hero-in">
          <p className="hero-status">
            <span className="dot" aria-hidden="true" />
            Nixxa · open source (MIT) · Linux · macOS · Windows · sandbox on Linux today
          </p>
          <h1 className="hero-title">NIXXA</h1>
          <p className="hero-sub">
            A sandboxed, terminal-native AI agent harness by <b>Sahildhillon0</b>. Every part is a sealed module
            behind a contract: the brain that thinks, the controller that decides, the sandbox that acts.{" "}
            <i>Replace one, and the rest never notice.</i>
          </p>
          <div className="hero-actions">
            <a className="btn btn-solid" href="#install">
              Get started
            </a>
            <a className="btn btn-ghost" href="https://github.com/Sahildhillon0/nixxa-harness">
              View on GitHub ↗
            </a>
          </div>
        </div>

        <div className="hero-figure">
          <div className="hero-canvas-wrap">
            <HeroCanvas />
          </div>
          <p className="figcap">
            Agents move inside the boundary and bounce off it. That ring is the sandbox: nothing crosses it.
          </p>
          <dl className="hero-specs">
            <dt>isolation</dt>
            <dd>bubblewrap · Landlock · seccomp (Linux)</dd>
            <dt>surfaces</dt>
            <dd>TUI · ACP editor · CI</dd>
            <dt>modules</dt>
            <dd>8, behind 1 contract</dd>
            <dt>stages</dt>
            <dd>19, each ends in something that runs</dd>
          </dl>
        </div>
      </div>
    </header>
  );
}
