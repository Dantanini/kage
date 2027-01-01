//! Measurement against a real repository, skipped unless asked for.
//!
//! The questions and the repository stay outside this source tree; the test
//! reads where they are from the environment, writes numbers only, and puts
//! the index it builds in the data directory it is given (use a scratch one).
//!
//! ```text
//! KAGE_SEARCH_REGRESS_REPO=/path/to/repository \
//! KAGE_SEARCH_REGRESS_DATA=/scratch/data \
//! KAGE_SEARCH_REGRESS_QUESTIONS=/path/questions.json \
//! KAGE_SEARCH_REGRESS_OUT=/path/result.json \
//!   cargo test -- --ignored regression_against_a_real_repository
//! ```
//!
//! `questions.json` is a list of `{"set": "name", "q": "question", "id":
//! "<sha256 of the passage that answers it>"}`. Enrichment is used when
//! `aug.jsonl` is already in `<data>/memsearch-index/regress/`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use super::command;
use super::search::{Corpus, Request};
use super::store::{self, Listing};

const DEPTH: usize = 100;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn position(list: &[usize], doc: Option<usize>) -> Option<usize> {
    let doc = doc?;
    list.iter().position(|&d| d == doc).map(|at| at + 1)
}

#[test]
#[ignore = "needs KAGE_SEARCH_REGRESS_REPO, _DATA, _QUESTIONS and _OUT"]
fn regression_against_a_real_repository() {
    let repo = env_path("KAGE_SEARCH_REGRESS_REPO").expect("KAGE_SEARCH_REGRESS_REPO");
    let data = env_path("KAGE_SEARCH_REGRESS_DATA").expect("KAGE_SEARCH_REGRESS_DATA");
    let questions = env_path("KAGE_SEARCH_REGRESS_QUESTIONS").expect("KAGE_SEARCH_REGRESS_QUESTIONS");
    let out = env_path("KAGE_SEARCH_REGRESS_OUT").expect("KAGE_SEARCH_REGRESS_OUT");
    let questions: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&questions).expect("questions file")).expect("questions are a JSON list");
    let index = store::index_dir(&data, "regress");

    // The nightly step: a full build, then a night with nothing changed.
    let _ = std::fs::remove_file(index.join(store::STORE_FILE));
    let clock = Instant::now();
    let built = store::refresh(&repo, &index, "regress").expect("first refresh");
    let build_seconds = clock.elapsed().as_secs_f64();
    let clock = Instant::now();
    let again = store::refresh(&repo, &index, "regress").expect("second refresh");
    let unchanged_seconds = clock.elapsed().as_secs_f64();
    assert!(again.unchanged(), "nothing changed between the two refreshes: {again:?}");

    // What a search loads.
    let clock = Instant::now();
    let stored = store::load(&index).expect("stored");
    let (fresh, _) = store::scan(&repo, Some(&stored), Listing::WorkTree).expect("scan");
    let enrichment = store::load_enrichment(&index);
    let load_seconds = clock.elapsed().as_secs_f64();

    // Do the passage ids agree with the enrichment written by the other
    // program? Markdown passages only: it never saw the logs.
    let markdown: HashSet<&str> = fresh
        .files
        .iter()
        .filter(|f| !store::is_log(&f.rel))
        .flat_map(|f| f.passages.iter().map(|p| p.id.as_str()))
        .collect();
    let enriched_known = enrichment.keys().filter(|id| markdown.contains(id.as_str())).count();
    let markdown_enriched = markdown.iter().filter(|id| enrichment.contains_key(**id)).count();

    let none = HashMap::new();
    let mut rows = Vec::new();
    let mut rank_seconds = 0.0;
    for (label, extra) in [("plain", &none), ("enriched", &enrichment)] {
        if label == "enriched" && enrichment.is_empty() {
            continue;
        }
        let corpus = Corpus::new(&fresh, extra);
        let by_id: HashMap<&str, usize> = corpus.ids().iter().enumerate().map(|(at, id)| (*id, at)).collect();
        for question in &questions {
            let text = question["q"].as_str().unwrap_or("");
            let target = question["id"].as_str().and_then(|id| by_id.get(id).copied());
            let request = Request { question: text.to_string(), ..Request::default() };
            let clock = Instant::now();
            let ranked = corpus.rank(&request, DEPTH);
            rank_seconds += clock.elapsed().as_secs_f64();
            rows.push(serde_json::json!({
                "text": label,
                "set": question["set"],
                "n": question["n"],
                "in_corpus": target.is_some(),
                "keyword": position(&ranked.keyword, target),
                "fuzzy": position(&ranked.fuzzy, target),
                "location": position(&ranked.location, target),
                "merged": position(&ranked.merged, target),
            }));
        }
    }

    // One whole search, the way the command runs it.
    let clock = Instant::now();
    let args = vec!["--data-dir".to_string(), data.to_string_lossy().into_owned(), "regression timing question".to_string()];
    let ran = command::run(&args, &repo, None, None);
    let command_seconds = clock.elapsed().as_secs_f64();
    assert!(ran.code < 2, "{}", ran.error);

    let report = serde_json::json!({
        "files": built.files,
        "passages": built.passages,
        "oversized": built.oversized,
        "distinct_passages": Corpus::new(&fresh, &none).len(),
        "markdown_passages": markdown.len(),
        "enrichment_rows": enrichment.len(),
        "enrichment_rows_matching_a_passage": enriched_known,
        "markdown_passages_with_enrichment": markdown_enriched,
        "seconds": {
            "build": build_seconds,
            "unchanged_night": unchanged_seconds,
            "load": load_seconds,
            "rank_per_question": rank_seconds / rows.len().max(1) as f64,
            "whole_command": command_seconds,
        },
        "optimized": !cfg!(debug_assertions),
        "rows": rows,
    });
    std::fs::write(&out, serde_json::to_vec(&report).expect("report")).expect("write the report");
    println!(
        "passages {} (distinct {}), enrichment rows {} of which {} match; build {:.1}s, unchanged night {:.2}s, load {:.2}s, whole command {:.2}s",
        built.passages,
        report["distinct_passages"],
        enrichment.len(),
        enriched_known,
        build_seconds,
        unchanged_seconds,
        load_seconds,
        command_seconds
    );
}
