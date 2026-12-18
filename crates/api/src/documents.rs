//! Document ingestion policy: which extensions
//! count as documents, how a document title is derived, and the shape of
//! the Markdown page written into the book.
//!
//! The extension allowlist is the pipeline's single source of truth: the
//! converter sidecar keeps its own identical list (`converter/app.py`) as a
//! defense-in-depth boundary, but routing decisions (native vs. sidecar)
//! live here. PDFs are *not* documents — they belong to the paper pipeline
//! (Pipeline A) — and `.md`/`.txt` skip conversion entirely (stored as-is).

use paperflow_core::models::DocumentRecord;

/// Extensions the document pipeline accepts (Pipeline C).
pub const DOCUMENT_EXTENSIONS: [&str; 6] = ["docx", "pptx", "xlsx", "epub", "md", "txt"];

/// Extensions stored as-is: Markdown and plain text need no conversion.
/// Everything else in
/// [`DOCUMENT_EXTENSIONS`] goes through the converter sidecar.
pub fn is_native(ext: &str) -> bool {
    ext == "md" || ext == "txt"
}

pub fn is_document_extension(ext: &str) -> bool {
    DOCUMENT_EXTENSIONS.contains(&ext)
}

/// The lowercased extension of `filename` without the dot (`"a/b.Notes.MD"`
/// -> `"md"`), or `None` when the file name carries no extension. Only the
/// extension is interpreted — the name is never a path (the bytes are the
/// content; multipart uploads from browsers carry bare file names anyway).
pub fn extension_of(filename: &str) -> Option<String> {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let ext = name.rsplit_once('.')?.1;
    if ext.is_empty() {
        None
    } else {
        Some(ext.to_ascii_lowercase())
    }
}

/// The file stem of `filename` (`"a/b.Notes.MD"` -> `"Notes"`), or `""`.
fn file_stem(filename: &str) -> String {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => String::new(),
    }
}

/// The document title: the converter's title when it has one (e.g. EPUB
/// metadata), otherwise the file stem. Whitespace is trimmed; an empty
/// result means the caller cannot derive a slug and must reject the upload.
pub fn document_title(conversion_title: &str, filename: &str) -> String {
    let title = conversion_title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    file_stem(filename)
}

/// Render the document Markdown page (heading, metadata table, body).
///
/// Mirrors [`crate::web_fetch::build_web_markdown`]: the title is the first
/// line (so [`crate::orchestrator::rewrite_md_heading`] can rewrite it on
/// rename) and the metadata is a pipe table. Unlike the paper/web builders
/// the body is stored exactly as ingested — `.md`/`.txt` are stored as-is
/// (Pipeline C), and the converter output is taken verbatim; only the
/// trailing whitespace is normalized so the file ends in exactly one
/// newline.
pub fn build_document_markdown(document: &DocumentRecord, body_markdown: &str) -> String {
    // Escape the angle brackets like the web builder does (titles and
    // formats are operator/user-supplied text).
    let safe_title = document.title.replace('<', "&lt;").replace('>', "&gt;");
    let safe_format = document.format.replace('<', "&lt;").replace('>', "&gt;");
    let mut lines = vec![format!("# {safe_title}"), String::new()];
    lines.push("| Field | Value |".to_string());
    lines.push("| --- | --- |".to_string());
    lines.push(format!("| Format | {safe_format} |"));
    let created = paperflow_core::text::head(&document.created_at, 10);
    lines.push(format!("| Ingested | {created} |"));
    lines.push(String::new());
    lines.push(body_markdown.trim_end().to_string());
    lines.push(String::new());
    paperflow_core::text::strip_unicode(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_of_is_bare_and_lowercase() {
        assert_eq!(extension_of("report.docx").as_deref(), Some("docx"));
        assert_eq!(extension_of("a/b/My.Chapter.EPUB").as_deref(), Some("epub"));
        assert_eq!(extension_of(r"C:\tmp\notes.MD").as_deref(), Some("md"));
        assert_eq!(extension_of("README"), None);
        assert_eq!(extension_of("archive."), None);
        // Only the last dot counts, so dotted names keep a usable stem.
        assert_eq!(extension_of("v1.2.final.pdf").as_deref(), Some("pdf"));
    }

    #[test]
    fn allowlist_matches_pipeline_c() {
        assert!(is_document_extension("docx") && is_document_extension("epub"));
        assert!(is_native("md") && is_native("txt"));
        assert!(!is_native("docx"));
        // PDFs belong to the paper pipeline, not to documents.
        assert!(!is_document_extension("pdf"));
        assert!(!is_document_extension("exe"));
    }

    #[test]
    fn title_prefers_the_conversion_then_the_stem() {
        assert_eq!(document_title("Real Title", "file-1.docx"), "Real Title");
        assert_eq!(document_title("   ", "file-1.docx"), "file-1");
        assert_eq!(document_title("", "a/b/My Notes.md"), "My Notes");
        assert_eq!(document_title("", "noext"), "");
    }

    #[test]
    fn markdown_shape_mirrors_the_web_builder() {
        let doc = DocumentRecord {
            id: 0,
            slug: "my-notes".into(),
            title: "My <Notes>".into(),
            format: "md".into(),
            markdown_path: "documents/my-notes.md".into(),
            created_at: "2026-06-01T12:34:56Z".into(),
        };
        let md = build_document_markdown(&doc, "# Inside\n\nBody text.\n\n\n");
        assert!(md.starts_with("# My &lt;Notes&gt;\n\n"), "{md}");
        assert!(md.contains("| Format | md |"));
        assert!(md.contains("| Ingested | 2026-06-01 |"));
        // The body is stored as-is (only trailing whitespace normalized).
        assert!(md.contains("# Inside\n\nBody text.\n"), "{md}");
        assert!(md.ends_with("Body text.\n"), "{md}");
    }

    #[test]
    fn markdown_strips_unicode() {
        let doc = DocumentRecord {
            id: 0,
            slug: "my-notes".into(),
            title: "My “Notes”—2026".into(),
            format: "md".into(),
            markdown_path: "documents/my-notes.md".into(),
            created_at: "2026-06-01T12:34:56Z".into(),
        };
        // Converted documents arrive from markitdown, which leaves ligatures
        // and typographic quotes behind.
        let md = build_document_markdown(&doc, "# Inside\n\nBody text…\n\n\n");
        assert!(md.starts_with("# My \"Notes\"-2026\n\n"), "{md}");
        assert!(md.contains("Body text...\n"), "{md}");
        assert!(md.is_ascii(), "generated Markdown should be ASCII: {md}");
    }
}
