//! Paperflow backend library: REST API, ingestion pipelines and the
//! zero-JS static site generator (the Rust port of `backend/`).

pub mod ai;
pub mod api;
pub mod converter;
pub mod documents;
pub mod ingest_jobs;
pub mod llm;
pub mod md_clean;
pub mod meta_repair;
pub mod orchestrator;
pub mod pdf_extract;
pub mod site_coord;
pub mod sitegen;
pub mod stash;
pub mod summarize;
pub mod web_fetch;
