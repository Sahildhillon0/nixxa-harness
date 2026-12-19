"use client";

import { useEffect, useState } from "react";

const links = [
  ["#modules", "Modules"],
  ["#features", "Features"],
  ["#modes", "Modes"],
  ["#policy", "Policy"],
  ["#audit", "Audit"],
  ["#accounts", "Accounts"],
  ["#integrations", "Knowledge"],
  ["#extend", "Extend"],
  ["#roadmap", "Roadmap"],
  ["#install", "Install"],
] as const;

export default function NavCapsule() {
  const [active, setActive] = useState("modules");
  const [open, setOpen] = useState(false);

  useEffect(() => {
    let ticking = false;
    const onScroll = () => {
      if (ticking) return;
      ticking = true;
      requestAnimationFrame(() => {
        ticking = false;
        const band = window.innerHeight * 0.25;
        let best = "";
        let bestDist = Infinity;
        for (const [href] of links) {
          const el = document.querySelector(href);
          if (!el) continue;
          const r = el.getBoundingClientRect();
          if (r.bottom < 0 || r.top > window.innerHeight) continue;
          const d = Math.abs(r.top - band);
          if (d < bestDist) {
            bestDist = d;
            best = href.slice(1);
          }
        }
        if (best) setActive(best);
      });
    };
    onScroll();
    window.addEventListener("scroll", onScroll, { passive: true });
    return () => window.removeEventListener("scroll", onScroll);
  }, []);

  return (
    <header className="capsule-wrap">
      <nav className="capsule" aria-label="Nixxa sections">
        <a className="capsule-brand" href="#top" aria-label="Nixxa home">
          <span className="capsule-glyph" aria-hidden="true">
            N
          </span>
          <span className="capsule-word">NIXXA</span>
        </a>
        <div className={`capsule-links${open ? " is-open" : ""}`}>
          {links.map(([href, label]) => (
            <a
              key={href}
              href={href}
              className="capsule-link"
              aria-current={active === href.slice(1) ? "true" : undefined}
              onClick={() => setOpen(false)}
            >
              {label}
            </a>
          ))}
          <a href="/docs" className="capsule-link" onClick={() => setOpen(false)}>
            Docs
          </a>
        </div>
        <a className="capsule-cta" href="#install">
          Get started
        </a>
        <button
          className="capsule-burger"
          aria-label={open ? "Close menu" : "Open menu"}
          aria-expanded={open}
          onClick={() => setOpen((o) => !o)}
        >
          <span />
          <span />
        </button>
      </nav>
    </header>
  );
}
