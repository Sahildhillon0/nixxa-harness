import NavCapsule from "@/components/NavCapsule";
import Hero from "@/components/Hero";
import Modules from "@/components/Modules";
import Features from "@/components/Features";
import Modes from "@/components/Modes";
import Policy from "@/components/Policy";
import Audit from "@/components/Audit";
import Accounts from "@/components/Accounts";
import Integrations from "@/components/Integrations";
import TerminalUI from "@/components/TerminalUI";
import Extend from "@/components/Extend";
import Roadmap from "@/components/Roadmap";
import Install from "@/components/Install";
import Footer from "@/components/Footer";

const directory = [
  "contracts",
  "brain",
  "controller",
  "sandbox",
  "db",
  "knowledge",
  "accounts",
  "harness",
];

export default function Home() {
  return (
    <>
      <NavCapsule />
      <main id="top">
        <Hero />

        <div className="directory" aria-hidden="true">
          <div className="wrap directory-inner">
            <span className="directory-item is-accent">cargo workspace</span>
            {directory.map((d) => (
              <span key={d} className="directory-item">
                {d}/
              </span>
            ))}
            <span className="directory-item">MIT · Rust 1.85+</span>
          </div>
        </div>

        <Modules />

        <div className="manifesto" role="note" aria-label="Project motto">
          <div className="wrap">
            <p className="manifesto-quote">
              Modules talk only through contracts. No module imports a sibling. Replace one, and{" "}
              <em>the rest never notice.</em>
            </p>
            <p className="manifesto-cite">The rule that makes the whole thing work · ARCHITECTURE.md</p>
          </div>
        </div>

        <Features />
        <Modes />
        <Policy />
        <Audit />
        <Accounts />
        <Integrations />
        <TerminalUI />
        <Extend />
        <Roadmap />
        <Install />
      </main>
      <Footer />
    </>
  );
}
