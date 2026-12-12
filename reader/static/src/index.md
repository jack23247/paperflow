# Paperflow

Welcome to your self-hosted knowledge base, optimized for e-ink readers.

This book is generated automatically from two pipelines:

- **Papers** — technical PDFs are extracted, summarized, and published as
  reflowable Markdown. See the `# Papers` section.
- **Web** — web articles ingested by URL are fetched, converted to Markdown,
  and published as their own page. See the `# Web` section.

Every page carries a **Contents** link in its title bar that leads to the
table-of-contents page, which lists every paper and web article as plain
HTML links — that is how you move between documents. The site is fully usable
with JavaScript disabled, and every font is served by the server.

## Reading on a Kindle

1. Open the Kindle web browser.
2. Navigate to the address shown by your administrator (port `8080`).
3. Open the **Contents** page from the title bar; every page is a plain
   HTML document with high-contrast, justified, monospace typography.
