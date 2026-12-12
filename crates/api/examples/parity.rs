//! Phase 0 fidelity harness: runs the Rust Pdfium extraction over the
//! `test-pdfs/` corpus and diffs it against the Python (pymupdf4llm)
//! goldens in `/tmp/paperflow-goldens/goldens.json`.
//!
//! Usage: `cargo run -p paperflow-api --example parity [goldens.json]`

use std::collections::BTreeMap;
use std::path::PathBuf;

use paperflow_api::pdf_extract;

#[derive(serde::Deserialize)]
struct Golden {
    markdown: String,
    metadata: GoldenMeta,
}

#[derive(serde::Deserialize)]
struct GoldenMeta {
    title: String,
    authors: Vec<String>,
    year: String,
    venue: String,
    doi: String,
}

fn heading_count(md: &str) -> usize {
    md.lines().filter(|l| l.starts_with('#')).count()
}

fn word_coverage(golden: &str, produced: &str) -> f64 {
    // Fraction of the golden's distinct words (lowercased, >= 4 chars) that
    // appear in the produced markdown: a text-preservation measure that is
    // insensitive to formatting differences.
    let words: std::collections::HashSet<String> = golden
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .filter(|w| w.chars().count() >= 4)
        .collect();
    if words.is_empty() {
        return 1.0;
    }
    let haystack = produced.to_lowercase();
    let found = words.iter().filter(|w| haystack.contains(*w)).count();
    found as f64 / words.len() as f64
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let goldens_path = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/paperflow-goldens/goldens.json"));
    let raw = std::fs::read_to_string(&goldens_path)
        .unwrap_or_else(|e| panic!("cannot read goldens {}: {e}", goldens_path.display()));
    let goldens: BTreeMap<String, Golden> =
        serde_json::from_str(&raw).expect("goldens.json parses");

    let mut meta_exact = 0usize;
    let mut meta_field_mismatches: Vec<(String, String)> = Vec::new();
    let mut total_coverage = 0.0f64;
    let mut rows: Vec<(String, usize, usize, f64, usize, usize)> = Vec::new();

    for (name, golden) in &goldens {
        eprintln!("processing {name}");
        let path = PathBuf::from("test-pdfs").join(name);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("SKIP {name}: {e}");
                continue;
            }
        };

        // One open document per PDF: Pdfium proved unstable when a large
        // document is opened repeatedly inside one process.
        let doc = match pdf_extract::PdfDoc::open(&bytes) {
            Ok(doc) => doc,
            Err(e) => {
                eprintln!("SKIP {name}: open failed: {e}");
                continue;
            }
        };

        // --- metadata parity ------------------------------------------------
        match doc.extract_metadata() {
            Ok(meta) => {
                let mut doc_ok = true;
                for (field, got, want) in [
                    ("title", meta.title.as_str(), golden.metadata.title.as_str()),
                    (
                        "authors",
                        meta.authors.join(", ").as_str(),
                        golden.metadata.authors.join(", ").as_str(),
                    ),
                    ("year", meta.year.as_str(), golden.metadata.year.as_str()),
                    ("venue", meta.venue.as_str(), golden.metadata.venue.as_str()),
                    ("doi", meta.doi.as_str(), golden.metadata.doi.as_str()),
                ] {
                    if got != want {
                        doc_ok = false;
                        meta_field_mismatches.push((
                            name.clone(),
                            format!("{field}: rust={got:?} python={want:?}"),
                        ));
                    }
                }
                if doc_ok {
                    meta_exact += 1;
                }
            }
            Err(e) => {
                meta_field_mismatches.push((name.clone(), format!("metadata error: {e}")));
            }
        }

        // --- markdown fidelity ----------------------------------------------
        let produced = doc.extract_markdown().unwrap_or_default();
        let coverage = word_coverage(&golden.markdown, &produced);
        total_coverage += coverage;
        rows.push((
            name.clone(),
            heading_count(&golden.markdown),
            heading_count(&produced),
            coverage,
            golden.markdown.len(),
            produced.len(),
        ));
    }

    println!(
        "\n{:->58} {:>7} {:>7} {:>9} {:>9} {:>9}",
        "file", "h-gold", "h-rust", "coverage", "len-gold", "len-rust"
    );
    let mut rows_sorted = std::mem::take(&mut rows);
    rows_sorted.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap());
    for (name, hg, hr, cov, lg, lr) in &rows_sorted {
        let short = {
            let chars: Vec<char> = name.chars().collect();
            if chars.len() > 56 {
                format!("{}…", chars[..55].iter().collect::<String>())
            } else {
                name.clone()
            }
        };
        println!("{short:>58} {hg:>7} {hr:>7} {cov:>9.3} {lg:>9} {lr:>9}");
    }

    let n = rows_sorted.len();
    println!("\nmetadata exact-match: {meta_exact}/{n} documents");
    if !meta_field_mismatches.is_empty() {
        println!("metadata mismatches:");
        for (name, detail) in &meta_field_mismatches {
            println!("  {name}: {detail}");
        }
    }
    println!(
        "mean word coverage: {:.3}",
        total_coverage / n.max(1) as f64
    );
    let total_gold: usize = rows_sorted.iter().map(|r| r.4).sum();
    let total_rust: usize = rows_sorted.iter().map(|r| r.5).sum();
    println!(
        "total chars: golden={total_gold} rust={total_rust} ratio={:.3}",
        total_rust as f64 / total_gold as f64
    );
}
