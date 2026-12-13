//! Deployment-contract tests: the reader must proxy /api/ to the backend,
//! and the converter sidecar must stay internal-only.
//!
//! Port of `backend/tests/test_deploy_config.py` (the converter tests are new
//! with the multi-format ingestion feature).
//!
//! The zero-JS management page (served by the reader) posts its forms
//! same-origin to relative ``/api/...`` actions. ``reader/nginx/reader.conf``
//! must therefore proxy ``/api/`` to the backend on the shared compose
//! network. This test pins that contract so a reader config change cannot
//! silently break the management page again (the forms would post into a
//! static server that has no API).
//!
//! The converter tests pin the security posture: no published ports, a
//! healthcheck, a pinned markitdown with the required extras, and the backend
//! wired to it.

use std::fs;
use std::path::PathBuf;

fn repo_file(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn reader_conf() -> String {
    repo_file("reader/nginx/reader.conf")
}

#[test]
fn reader_conf_proxies_api_to_backend() {
    let conf = reader_conf();
    assert!(conf.contains("location /api/ {"));
    assert!(conf.contains("proxy_pass http://backend:8000;"));
}

#[test]
fn reader_conf_allows_uploads_through_proxy() {
    // PDF uploads (up to MAX_UPLOAD_MB) travel through the /api/ proxy;
    // nginx's default client_max_body_size of 1m would 413 them.
    let conf = reader_conf();
    assert!(conf.contains("client_max_body_size"));
}

#[test]
fn backend_compose_forwards_documented_env_vars_and_uses_health_probe() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let compose = fs::read_to_string(root.join("docker/backend/docker-compose.yml"))
        .expect("docker/backend/docker-compose.yml");
    for var in [
        "SITE_TITLE:",
        "MAX_UPLOAD_MB:",
        "ENABLE_SUMMARIZATION:",
        "ENABLE_MD_CLEANUP:",
        "ENABLE_META_REPAIR:",
        "READER_URL:",
    ] {
        assert!(compose.contains(var), "missing {var} in backend compose");
    }
    assert!(compose.contains("http://127.0.0.1:8000/health"));
}

#[test]
fn backend_published_port_is_loopback_only() {
    // The API must never be reachable from the network: the reader is the
    // only published surface and its /api/ proxy carries the management
    // traffic (optionally behind MANAGE_USER/MANAGE_PASSWORD). The backend's
    // host port binds to loopback for host-local operations only.
    let compose = repo_file("docker/backend/docker-compose.yml");
    assert!(
        compose.contains("\"127.0.0.1:${BACKEND_PORT:-8000}:8000\""),
        "backend port must bind to 127.0.0.1 only, never to all interfaces"
    );
}

#[test]
fn converter_compose_is_internal_only_with_healthcheck() {
    let compose = repo_file("converter/docker-compose.yml");
    // The converter must never be reachable from outside the compose network.
    assert!(
        !compose.contains("ports:"),
        "converter compose must not publish ports"
    );
    assert!(compose.contains("healthcheck:"));
    assert!(compose.contains("restart: unless-stopped"));
    assert!(compose.contains("image: paperflow-converter"));
    // The body cap stays in step with the upload limit.
    assert!(compose.contains("MAX_CONVERT_MB: ${MAX_UPLOAD_MB:-50}"));
}

#[test]
fn converter_image_pins_markitdown_with_required_extras() {
    let reqs = repo_file("converter/requirements.txt");
    assert!(
        reqs.contains("markitdown[docx,pdf,pptx,xlsx]=="),
        "requirements.txt must pin markitdown with the docx/pdf/pptx/xlsx extras"
    );
    let dockerfile = repo_file("converter/Dockerfile");
    assert!(dockerfile.contains("python:3.12-slim"));
    // The service must not run as root.
    assert!(dockerfile.contains("USER converter"));
}

#[test]
fn backend_compose_depends_on_a_healthy_converter() {
    let compose = repo_file("docker/backend/docker-compose.yml");
    assert!(
        compose.contains("../../converter/docker-compose.yml"),
        "backend compose must include the converter (standalone backend needs it)"
    );
    // Hardcoded service-to-service URL, like the bot's PAPERFLOW_API_URL.
    assert!(compose.contains("CONVERTER_URL: http://converter:8000"));
    assert!(compose.contains("condition: service_healthy"));
}

#[test]
fn converter_app_allowlists_the_supported_extensions() {
    let app = repo_file("converter/app.py");
    for ext in ["pdf", "docx", "pptx", "xlsx", "epub"] {
        assert!(
            app.contains(&format!("\".{ext}\"")),
            "converter allowlist is missing .{ext}"
        );
    }
    // No LLM client and no plugins: conversion is strictly local.
    assert!(!app.contains("llm_client="));
    assert!(app.contains("enable_plugins=False"));
}
