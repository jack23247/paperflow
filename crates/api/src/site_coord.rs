//! Book source-tree coordinator (port of `backend/site_coord.py`).
//!
//! All mutations of the book tree go through [`BookCoordinator`], which
//! guarantees (under the caller-held processing lock):
//!
//! * work happens in a scratch directory `<data>/work/<id>/static`;
//! * the live tree is only touched at commit time;
//! * a commit publishes a *generation* — the complete `src/` and `book/`
//!   trees — staged under `static/.publish.new` on the destination
//!   filesystem, then swapped in with directory renames while the previous
//!   generation waits in `static/.publish.old`. The live tree is never
//!   emptied in place, and the only step that may cross filesystems copies
//!   into a directory nothing is served from;
//! * a failed build, a failed commit or a crash never corrupts the live
//!   tree: a failed commit compensates its own half-done swap, and a crash
//!   between the renames is completed (or discarded) deterministically by
//!   [`BookCoordinator::new`] at startup, so the reader is never served a
//!   half-written `book/` directory nor left without one;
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

// --- Publication layout ---------------------------------------------------------------
//
// Hidden areas under the static directory that make commits crash-safe.
// Nothing here is ever served: the reader's root is `book/`, and the
// dot-prefixed names are excluded from staging copies.

/// The staged copy of the generation about to be published.
const PUBLISH_NEW: &str = ".publish.new";
/// The previous generation, retained until the swap is confirmed.
const PUBLISH_OLD: &str = ".publish.old";
/// The marker proving `.publish.new` holds a complete generation and a swap
/// may be half-done. Its presence is what makes startup recovery finish
/// rather than discard an interrupted publication.
const PUBLISH_PENDING: &str = ".publish.pending";
/// The legacy backup name kept by versions before this protocol; cleaned up
/// on startup so upgraded volumes converge on the new layout.
const LEGACY_OLD_BOOK: &str = ".book.old";

/// The trees that make up one generation, in swap order.
const GENERATION_PARTS: [&str; 2] = ["src", "book"];

/// Top-level names a staging copy must not carry: build outputs and the
/// publication machinery itself.
const STAGE_SKIP: [&str; 5] = [
    "book",
    LEGACY_OLD_BOOK,
    PUBLISH_NEW,
    PUBLISH_OLD,
    PUBLISH_PENDING,
];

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
    /// previous process (spec: restart drops work) and resolves any
    /// publication the previous process left half-done.
    pub fn new(settings: &Settings) -> Result<Self, BuildError> {
        let work_root = settings.work_dir();
        fs::create_dir_all(&work_root)
            .map_err(|e| BuildError::msg(format!("could not create the work directory: {e}")))?;
        let coordinator = Self {
            settings: settings.clone(),
            work_root,
        };
        coordinator.cleanup_orphans();
        coordinator.recover_publication();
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
                copy_tree_filtered(self.static_dir(), &staged, &STAGE_SKIP)?;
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

    /// Publish a staged generation: stage it on the destination filesystem,
    /// then swap it in with directory renames.
    ///
    /// The live tree is never modified in place. The complete generation
    /// (`src/` + `book/`) first lands in `.publish.new/` — the only step
    /// that may cross filesystems, into a directory nothing is served from —
    /// then a marker proves the copy is complete, then each component is
    /// swapped with two renames while the previous generation waits in
    /// `.publish.old/`. A crash at any point leaves either the old
    /// generation, the new one, or a state [`BookCoordinator::new`]
    /// completes deterministically at startup; a failure inside this
    /// function compensates its own half-done swap so the live tree matches
    /// the database the caller is about to roll back.
    pub fn commit(&self, work: &Path) -> Result<(), BuildError> {
        let staged = work.join("static");
        let staged_src = staged.join("src");
        let staged_book = staged.join("book");

        if !staged_book.is_dir() {
            return Err(BuildError::msg("staged build produced no book directory"));
        }

        let static_dir = self.static_dir();
        let publish_new = static_dir.join(PUBLISH_NEW);
        let publish_old = static_dir.join(PUBLISH_OLD);
        let pending = static_dir.join(PUBLISH_PENDING);

        let result = (|| -> io::Result<()> {
            // Recovery owns leftover publication state at startup, but a
            // commit must never build on top of it.
            remove_any(&publish_new);
            remove_any(&publish_old);
            remove_any(&pending);

            // 1. The complete generation, on the destination filesystem.
            fs::create_dir_all(&publish_new)?;
            copy_tree(&staged_src, &publish_new.join("src"))?;
            copy_tree(&staged_book, &publish_new.join("book"))?;

            // 2. The marker: from here a crash means an interrupted swap,
            //    which startup recovery finishes rather than discards.
            fs::write(
                &pending,
                format!("{}\n", paperflow_core::timeutil::utc_now_iso()),
            )?;

            // 3. Swap each component: live out to `.publish.old`, the new
            //    copy in. The old generation stays on disk until step 4
            //    confirms the publication.
            for part in GENERATION_PARTS {
                let live = static_dir.join(part);
                if live.exists() {
                    fs::create_dir_all(&publish_old)?;
                    fs::rename(&live, publish_old.join(part))?;
                }
                fs::rename(publish_new.join(part), &live)?;
            }

            // 4. Publication confirmed: the previous generation may go. The
            //    cleanup is best effort — leftovers are harmless and
            //    recovered at startup.
            remove_any(&publish_old);
            remove_any(&publish_new);
            remove_any(&pending);
            Ok(())
        })();
        if let Err(exc) = result {
            // Compensate a half-done swap: put every component whose old
            // generation is still retained back in place, and clear the
            // publication machinery. The live tree then matches the
            // database the caller rolls back.
            for part in GENERATION_PARTS {
                let old_part = publish_old.join(part);
                if old_part.exists() {
                    remove_any(&static_dir.join(part));
                    let _ = fs::rename(&old_part, static_dir.join(part));
                }
                remove_any(&publish_new.join(part));
            }
            remove_any(&publish_old);
            remove_any(&publish_new);
            remove_any(&pending);
            // A commit failure must surface as a BuildError (the caller rolls
            // the DB change back), not as a raw 500.
            return Err(BuildError::msg(format!(
                "committing the book tree failed: {exc}"
            )));
        }
        tracing::info!("book tree committed from {}", work.display());
        Ok(())
    }

    /// Complete or discard a publication the previous process left
    /// half-done.
    ///
    /// The marker proves `.publish.new` holds a complete generation, so an
    /// interrupted swap is *finished*: each component whose new copy is
    /// still staged is swapped into place, and a component that went missing
    /// entirely is restored from the retained previous generation rather
    /// than left absent. A marker-less `.publish.new` is a partial copy
    /// whose swap never began and is discarded; the live tree is untouched
    /// either way. A `.book.old` from a version before this protocol is
    /// cleaned up so upgraded volumes converge on the new layout.
    fn recover_publication(&self) {
        let static_dir = self.static_dir();
        let publish_new = static_dir.join(PUBLISH_NEW);
        let publish_old = static_dir.join(PUBLISH_OLD);
        let pending = static_dir.join(PUBLISH_PENDING);

        remove_any(&static_dir.join(LEGACY_OLD_BOOK));

        if !publish_new.exists() {
            // Nothing staged: a leftover marker or old dir is debris.
            remove_any(&pending);
            remove_any(&publish_old);
            return;
        }
        if !pending.exists() {
            // An incomplete copy: the swap never began.
            if let Err(exc) = fs::remove_dir_all(&publish_new) {
                tracing::warn!("could not discard the incomplete publication: {exc}");
            }
            remove_any(&publish_old);
            return;
        }

        // A complete generation with a swap that may be half-done: finish it.
        for part in GENERATION_PARTS {
            let live = static_dir.join(part);
            let new_part = publish_new.join(part);
            let old_part = publish_old.join(part);
            if new_part.exists() {
                if live.exists() {
                    if let Err(exc) =
                        fs::create_dir_all(&publish_old).and_then(|_| fs::rename(&live, &old_part))
                    {
                        tracing::warn!("publication recovery could not retire {part}: {exc}");
                        continue;
                    }
                }
                if let Err(exc) = fs::rename(&new_part, &live) {
                    tracing::warn!("publication recovery could not publish {part}: {exc}");
                }
            } else if !live.exists() && old_part.exists() {
                // Defensive: the component went missing mid-swap with no new
                // copy staged. Serve the retained previous generation rather
                // than nothing.
                if let Err(exc) = fs::rename(&old_part, &live) {
                    tracing::warn!("publication recovery could not restore {part}: {exc}");
                }
            }
        }
        remove_any(&publish_old);
        remove_any(&publish_new);
        remove_any(&pending);
    }
}

/// Remove a path whether it is a directory, a file or absent. The
/// publication machinery tolerates sabotage (a file where a directory
/// belongs) by removing whatever is there instead of failing on a type
/// mismatch.
fn remove_any(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Recursive directory copy (like `shutil.copytree(dirs_exist_ok=True)`),
/// optionally skipping top-level names (files and directories alike).
fn copy_tree_filtered(src: &Path, dst: &Path, skip_top: &[&str]) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if skip_top.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let target = dst.join(&name);
        if entry.path().is_dir() {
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
