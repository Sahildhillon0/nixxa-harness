"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";

export default function DocsNav({ pages }: { pages: { slug: string; title: string }[] }) {
  const path = usePathname();
  return (
    <nav className="docs-nav" aria-label="User guide">
      <Link href="/docs" className="docs-nav-link" aria-current={path === "/docs" ? "page" : undefined}>
        Overview
      </Link>
      {pages.map((page) => {
        const href = `/docs/${page.slug}`;
        return (
          <Link key={page.slug} href={href} className="docs-nav-link" aria-current={path === href ? "page" : undefined}>
            {page.title}
          </Link>
        );
      })}
    </nav>
  );
}
