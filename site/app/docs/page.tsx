import type { Metadata } from "next";
import Link from "next/link";
import { listDocs, renderDoc } from "@/lib/docs";

export const metadata: Metadata = {
  title: "User guide · Nixxa",
  description: "Install Nixxa, set up a model, and learn its modes, policy, audit, editor and CI use.",
};

export default function DocsIndex() {
  const index = renderDoc("index");
  const intro = index?.html.split("<h2")[0] ?? "";
  return (
    <article className="docs-article">
      <div dangerouslySetInnerHTML={{ __html: intro }} />
      <ul className="docs-cards">
        {listDocs().map((page) => (
          <li key={page.slug}>
            <Link href={`/docs/${page.slug}`} className="docs-card">
              <span className="docs-card-title">{page.title}</span>
              <span className="docs-card-summary">{page.summary}</span>
            </Link>
          </li>
        ))}
      </ul>
    </article>
  );
}
