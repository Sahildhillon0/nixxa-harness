import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { listDocs, renderDoc } from "@/lib/docs";

// Every page is made at build time from docs/*.md; any other slug is a 404.
export const dynamicParams = false;

export function generateStaticParams() {
  return listDocs().map((page) => ({ slug: page.slug }));
}

export async function generateMetadata({ params }: { params: Promise<{ slug: string }> }): Promise<Metadata> {
  const { slug } = await params;
  const page = listDocs().find((p) => p.slug === slug);
  return { title: `${page?.title ?? "Docs"} · Nixxa`, description: page?.summary };
}

export default async function DocPage({ params }: { params: Promise<{ slug: string }> }) {
  const { slug } = await params;
  const doc = renderDoc(slug);
  if (!doc) notFound();
  const source = `https://github.com/Sahildhillon0/nixxa-harness/edit/main/docs/${slug}.md`;
  return (
    <article className="docs-article">
      <div dangerouslySetInnerHTML={{ __html: doc.html }} />
      <p className="docs-edit">
        <a href={source}>Edit this page on GitHub ↗</a>
      </p>
    </article>
  );
}
