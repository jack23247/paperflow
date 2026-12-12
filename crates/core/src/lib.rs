//! Shared domain types, configuration and SQLite persistence for Paperflow.
//!
//! Mirrors the Python `backend/` core modules (`config.py`, `models.py`,
//! `db.py`, `timeutil.py`) one-to-one so the Rust stack keeps the same
//! environment variables, SQLite schema and record shapes.

pub mod config;
pub mod db;
pub mod models;
pub mod text;
pub mod timeutil;
