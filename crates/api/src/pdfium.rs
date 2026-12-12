//! Process-wide Pdfium bootstrap.
//!
//! `pdfium-render` binds to the Pdfium C library at run time. The library is
//! located in this order:
//!
//! 1. the directory named by `PDFIUM_LIB_PATH`;
//! 2. `vendor/pdfium/lib` next to the crate manifest (development checkouts);
//! 3. the directory of the running executable;
//! 4. the current working directory;
//! 5. the system library (`Pdfium::bind_to_system_library`).
//!
//! The Docker image installs `libpdfium` into the runtime image, so step 5
//! covers production; the earlier steps cover local development.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use pdfium_render::prelude::{Pdfium, PdfiumError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PdfiumSetupError {
    #[error("no usable Pdfium library found (set PDFIUM_LIB_PATH to a directory containing {lib}): {source}")]
    NotFound { lib: String, source: PdfiumError },
}

static PDFIUM: OnceLock<Result<Pdfium, PdfiumSetupError>> = OnceLock::new();

/// The process-wide [`Pdfium`] instance (bound once, thread-safe bindings).
pub fn pdfium() -> Result<&'static Pdfium, &'static PdfiumSetupError> {
    PDFIUM.get_or_init(bind).as_ref()
}

fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(path) = std::env::var("PDFIUM_LIB_PATH") {
        if !path.trim().is_empty() {
            dirs.push(PathBuf::from(path));
        }
    }
    dirs.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("vendor")
            .join("pdfium")
            .join("lib"),
    );
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    dirs
}

fn bind() -> Result<Pdfium, PdfiumSetupError> {
    let lib_name = Pdfium::pdfium_platform_library_name();
    let mut last_error = None;
    for dir in candidate_dirs() {
        let candidate = dir.join(&lib_name);
        if !candidate.exists() {
            continue;
        }
        match Pdfium::bind_to_library(&candidate) {
            Ok(bindings) => return Ok(Pdfium::new(bindings)),
            Err(err) => last_error = Some(err),
        }
    }
    match Pdfium::bind_to_system_library() {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        Err(err) => Err(PdfiumSetupError::NotFound {
            lib: lib_name.to_string_lossy().into_owned(),
            source: last_error.unwrap_or(err),
        }),
    }
}
