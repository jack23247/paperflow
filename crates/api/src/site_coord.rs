//! Book source-tree coordinator (port of `backend/site_coord.py`).
//!
//! All mutations of the book tree go through [`BookCoordinator`], which
//! guarantees (under the caller-held processing lock):
//!
//! * work happens in a scratch directory `<data>/work/<id>/static`;
//! * the live tree is only touched at commit time;
//! * a failed build or crash never corrupts the live tree or the served site;
//! * the static site is swapped in via directory renames, so the reader is
//!   never served a half-written `book/` directory;
//! * builds run the in-process zero-JS site generator
//!   ([`crate::sitegen::SiteGenerator`]), which emits every page with a
//!   static `Hub` link back to `toc.html` — no subprocess, no JavaScript.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use paperflow_core::config::Settings;
use thiserror::Error;

use crate::ai::AiPanel;
use crate::sitegen::{SiteGenerator, TOC_PAGE};

pub const PAPERS_START: &str = "<!-- managed:papers:start -->";
pub const PAPERS_END: &str = "<!-- managed:papers:end -->";
pub const DOCUMENTS_START: &str = "<!-- managed:documents:start -->";
pub const DOCUMENTS_END: &str = "<!-- managed:documents:end -->";
pub const WEB_START: &str = "<!-- managed:web:start -->";
pub const WEB_END: &str = "<!-- managed:web:end -->";

/// Raised when site generation or the commit fails; the live tree is untouched.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct BuildError(pub String);

impl BuildError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Rewrite the managed Papers/Documents/Web sections of SUMMARY.md,
/// preserving other content.
pub fn update_summary_md(
    summary_path: &Path,
    paper_entries: &[(String, String)],
    document_entries: &[(String, String)],
    web_entries: &[(String, String)],
) -> io::Result<()> {
    let text = if summary_path.exists() {
        fs::read_to_string(summary_path)?
    } else {
        "# Summary\n".to_string()
    };

    let papers_body = entries_body(paper_entries);
    let documents_body = entries_body(document_entries);
    let web_body = entries_body(web_entries);
    let text = replace_section(&text, PAPERS_START, PAPERS_END, &papers_body, "Papers");
    let text = replace_section(
        &text,
        DOCUMENTS_START,
        DOCUMENTS_END,
        &documents_body,
        "Documents",
    );
    let text = replace_section(&text, WEB_START, WEB_END, &web_body, "Web");
    if let Some(parent) = summary_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(summary_path, text)
}

fn entries_body(entries: &[(String, String)]) -> String {
    entries
        .iter()
        .map(|(label, path)| format!("- [{label}]({path})"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace one managed section: between the markers when both are present,
/// appended as a new `# {title}` section otherwise (empty bodies never add a
/// section).
fn replace_section(content: &str, start: &str, end: &str, body: &str, title: &str) -> String {
    if let Some(start_idx) = content.find(start) {
        if let Some(end_rel) = content[start_idx..].find(end) {
            let head = &content[..start_idx];
            let tail = &content[start_idx + end_rel + end.len()..];
            return format!("{head}{start}\n{body}\n{end}{tail}");
        }
    }
    if body.is_empty() {
        return content.to_string();
    }
    format!(
        "{}\n\n# {title}\n\n{start}\n{body}\n{end}\n",
        content.trim_end()
    )
}

/// Staging, building and committing changes to the book tree.
pub struct BookCoordinator {
    settings: Settings,
    work_root: PathBuf,
}

impl BookCoordinator {
    /// Prepare the coordinator; also wipes stale work dirs left over from a
    /// previous process (spec: restart drops work).
    pub fn new(settings: &Settings) -> Result<Self, BuildError> {
        let work_root = settings.work_dir();
        fs::create_dir_all(&work_root)
            .map_err(|e| BuildError::msg(format!("could not create the work directory: {e}")))?;
        let coordinator = Self {
            settings: settings.clone(),
            work_root,
        };
        coordinator.cleanup_orphans();
        Ok(coordinator)
    }

    pub fn static_dir(&self) -> &Path {
        &self.settings.static_dir
    }

    // --- staging ----------------------------------------------------------------

    /// Copy the live book tree into a fresh scratch work directory.
    ///
    /// The whole tree is copied (not just `src/`) so that everything the site
    /// generator reads — e.g. `theme/style.css` and `theme/fonts/` — is
    /// present in the staged copy. Build outputs (`book/`, `.book.old`) are
    /// excluded; the generator regenerates them.
    pub fn stage(&self) -> Result<PathBuf, BuildError> {
        let work = self
            .work_root
            .join(uuid::Uuid::new_v4().simple().to_string());
        let staged = work.join("static");
        let result = (|| -> io::Result<()> {
            if self.static_dir().is_dir() {
                copy_tree_filtered(self.static_dir(), &staged, &["book", ".book.old"])?;
            } else {
                fs::create_dir_all(&staged)?;
            }
            let src = staged.join("src");
            if !src.is_dir() {
                fs::create_dir_all(src)?;
            }
            Ok(())
        })();
        if let Err(exc) = result {
            // An unreadable/unremovable file in the live tree must surface as
            // a clean BuildError (API 500 with detail), not a raw 500.
            let _ = fs::remove_dir_all(&work);
            return Err(BuildError::msg(format!(
                "staging the book tree failed: {exc}"
            )));
        }
        Ok(work)
    }

    pub fn discard(&self, work: &Path) {
        let _ = fs::remove_dir_all(work);
    }

    /// Remove all scratch directories left over from a previous process.
    pub fn cleanup_orphans(&self) {
        if !self.work_root.is_dir() {
            return;
        }
        if let Ok(children) = fs::read_dir(&self.work_root) {
            for child in children.filter_map(|entry| entry.ok()) {
                if child.path().is_dir() {
                    let _ = fs::remove_dir_all(child.path());
                }
            }
        }
    }

    // --- build & commit -------------------------------------------------------------

    /// Run the in-process site generator on the staged tree; returns a log line.
    ///
    /// ``ai`` is the panel rendered into ``manage.html``; ``None`` renders no AI
    /// section, which is what a build with no configured model produces.
    pub fn build(&self, work: &Path, ai: Option<&AiPanel>) -> Result<String, BuildError> {
        let staged = work.join("static");
        let generator = match ai {
            Some(panel) => SiteGenerator::new().with_ai(panel.clone()),
            None => SiteGenerator::new(),
        };
        let pages = generator
            .build_book(&staged, &self.settings.site_title)
            .map_err(|exc| BuildError::msg(format!("site generation failed: {exc}")))?;
        tracing::info!("site build ok in {staged:?}; {pages} page(s) rendered");
        Ok(format!(
            "generated {pages} content page(s) + {TOC_PAGE} in {}",
            staged.display()
        ))
    }

    /// Replace the live source tree and atomically swap in the new book.
    pub fn commit(&self, work: &Path) -> Result<(), BuildError> {
        let staged_src = work.join("static").join("src");
        let staged_book = work.join("static").join("book");
        let live_src = self.static_dir().join("src");
        let live_book = self.static_dir().join("book");
        let old_book = self.static_dir().join(".book.old");

        if !staged_book.is_dir() {
            return Err(BuildError::msg("staged build produced no book directory"));
        }

        // 1. Mirror the staged source tree into the live tree.
        // 2. Swap the built site in one rename, keeping the serving window
        //    safe.
        let result = (|| -> io::Result<()> {
            if live_src.is_dir() {
                for child in fs::read_dir(&live_src)? {
                    let child = child?.path();
                    if child.is_dir() {
                        let _ = fs::remove_dir_all(&child);
                    } else {
                        match fs::remove_file(&child) {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
            } else {
                fs::create_dir_all(&live_src)?;
            }
            copy_tree(&staged_src, &live_src)?;

            if old_book.exists() {
                fs::remove_dir_all(&old_book)?;
            }
            if live_book.exists() {
                fs::rename(&live_book, &old_book)?;
            }
            move_dir(&staged_book, &live_book)?;
            let _ = fs::remove_dir_all(&old_book);
            Ok(())
        })();
        // A commit failure must surface as a BuildError (the caller rolls the
        // DB change back), not as a raw 500.
        result.map_err(|exc| BuildError::msg(format!("committing the book tree failed: {exc}")))?;
        tracing::info!("book tree committed from {}", work.display());
        Ok(())
    }
}

/// Recursive directory copy (like `shutil.copytree(dirs_exist_ok=True)`),
/// optionally skipping top-level directory names.
fn copy_tree_filtered(src: &Path, dst: &Path, skip_top: &[&str]) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let target = dst.join(&name);
        if entry.path().is_dir() {
            if skip_top.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    copy_tree_filtered(src, dst, &[])
}

/// Move a directory: rename when possible, copy + delete across filesystems
/// (like `shutil.move`).
fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            // EXDEV: cross-device link — fall back to copy + delete.
            copy_tree(from, to)?;
            fs::remove_dir_all(from)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_section_between_markers() {
        let content = format!(
            "# Summary\n\n- [Intro](index.md)\n\n{PAPERS_START}\n- [Old](papers/old.md)\n{PAPERS_END}\n"
        );
        let out = replace_section(
            &content,
            PAPERS_START,
            PAPERS_END,
            "- [New](papers/new.md)",
            "Papers",
        );
        assert!(out.contains("- [New](papers/new.md)"));
        assert!(!out.contains("papers/old.md"));
        assert!(out.starts_with("# Summary\n\n- [Intro](index.md)\n"));
    }

    #[test]
    fn replace_section_appends_when_markers_missing() {
        let out = replace_section(
            "# Summary\n",
            PAPERS_START,
            PAPERS_END,
            "- [A](a.md)",
            "Papers",
        );
        assert_eq!(
            out,
            format!("# Summary\n\n# Papers\n\n{PAPERS_START}\n- [A](a.md)\n{PAPERS_END}\n")
        );
    }

    #[test]
    fn replace_section_empty_body_never_appends() {
        let out = replace_section("# Summary\n", PAPERS_START, PAPERS_END, "", "Papers");
        assert_eq!(out, "# Summary\n");
    }

    #[test]
    fn update_summary_md_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SUMMARY.md");
        update_summary_md(
            &path,
            &[("Paper A".to_string(), "papers/a.md".to_string())],
            &[("Doc D".to_string(), "documents/d.md".to_string())],
            &[("Site B".to_string(), "web/b.md".to_string())],
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Summary\n"));
        assert!(text.contains(&format!(
            "{PAPERS_START}\n- [Paper A](papers/a.md)\n{PAPERS_END}"
        )));
        assert!(text.contains(&format!(
            "{DOCUMENTS_START}\n- [Doc D](documents/d.md)\n{DOCUMENTS_END}"
        )));
        assert!(text.contains(&format!("{WEB_START}\n- [Site B](web/b.md)\n{WEB_END}")));
        // Sections appear in the managed order: Papers, Documents, Web.
        let papers_at = text.find(PAPERS_START).unwrap();
        let documents_at = text.find(DOCUMENTS_START).unwrap();
        let web_at = text.find(WEB_START).unwrap();
        assert!(papers_at < documents_at && documents_at < web_at);
        // A second run replaces in place (markers now exist).
        update_summary_md(&path, &[], &[], &[]).unwrap();
        let text2 = fs::read_to_string(&path).unwrap();
        assert!(!text2.contains("papers/a.md"));
        assert!(text2.contains(PAPERS_START));
    }
}
