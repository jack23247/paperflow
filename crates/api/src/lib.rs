//! Paperflow backend library: REST API, ingestion pipelines and the
//! zero-JS static site generator (the Rust port of `backend/`).

pub mod api;
pub mod converter;
pub mod documents;
pub mod llm;
pub mod md_clean;
pub mod meta_repair;
pub mod orchestrator;
pub mod pdf_extract;
pub mod pdfium;
pub mod site_coord;
pub mod sitegen;
pub mod summarize;
pub mod web_fetch;
