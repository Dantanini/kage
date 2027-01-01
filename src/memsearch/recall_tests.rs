use super::recall::{Audience, lookup_with};
use super::search::Request;
use super::store::testkit::*;
use super::vector::Scores;
use super::{command, split::passage_id};
use crate::kokoro::repo_files::CONVERSATION_LOG;
use serde_json::json;
use std::path::Path;

const SCENE: &str = "他在公車站單膝跪下，拿出戒指，問她願不願意嫁給他。";
const BOOK: &str = "書店準備打烊，櫃台店員從展示櫃撤下最後一本《求婚指南》。";
const NOTE: &str = "The amber lighthouse keeps its light on past midnight. Code word ZX997.";
const PRIVATE: &str = "求婚之後發生什麼事只有下一版會揭露，這一頁只讓編輯知道。";

fn policy(data: &Path, repo: &Path) {
    write(
        data,
        "memsearch-index/recall.json",
        &json!({
            (repo.canonicalize().unwrap().to_str().unwrap()):{"index":"local",
            "readers":{"works":["reader","editor"],"works/00.md":["editor"],"works/secret.md":["editor"],
                       "notes":["reader","editor"]}}
        })
        .to_string(),
    );
    std::fs::create_dir_all(data.join("memsearch-index/local/works/vec")).unwrap();
    std::fs::create_dir_all(data.join("memsearch-index/local/vec")).unwrap();
}

fn turn(role: &str) -> Audience<'_> {
    Audience::Turn {
        role,
        trace: "t1-m12",
        shared: &[],
    }
}

#[test]
fn hybrid_recall_filters_every_copy_before_scoring_and_keeps_fiction_separate() {
    let repo = repo_with(&[
        ("works/00.md", SCENE),
        ("works/03.md", BOOK),
        ("works/secret.md", PRIVATE),
        ("works/02.md", &format!("## 第一章\n\n{SCENE}")),
        ("notes/list.md", NOTE),
        ("unknown.md", PRIVATE),
    ]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let request = Request {
        question: "哪一幕有人求婚？".into(),
        ..Default::default()
    };
    for role in ["reader", "editor"] {
        let result = lookup_with(repo.path(), Some(data.path()), &request, turn(role), None, |input| {
            assert_eq!(input.question, request.question);
            assert_eq!(input.works.contains_key(passage_id(PRIVATE).as_str()), role == "editor");
            assert!(!input.memory.contains_key(passage_id(PRIVATE).as_str()));
            assert_eq!(input.memory.len(), 1);
            Ok(Scores {
                memory: vec![(passage_id(NOTE), 0.66)],
                works: vec![
                    (passage_id(PRIVATE), 0.99),
                    (passage_id(SCENE), 0.95),
                    (passage_id(BOOK), 0.2),
                ],
                ..Default::default()
            })
        })
        .unwrap();
        let works: Vec<_> = result.hits.iter().filter(|h| h.rel.starts_with("works/")).collect();
        assert_eq!(
            works[0].rel,
            if role == "reader" {
                "works/02.md"
            } else {
                "works/secret.md"
            }
        );
        if role == "reader" {
            assert_eq!(works[0].copies, 0);
            assert_eq!(works[0].section, "第一章");
            assert!(result.hits.iter().all(|h| h.snippet != PRIVATE));
        }
        assert!(result.hits.iter().any(|h| h.snippet == NOTE));
        assert!(result.prompt().contains("虛構"));
    }
}

#[test]
fn hybrid_recall_applies_live_date_path_edit_and_delete_checks_and_never_guesses_an_index() {
    let repo = repo_with(&[
        ("notes/2030-01-01.md", SCENE),
        ("notes/2031-01-01.md", BOOK),
        ("works/c.md", NOTE),
    ]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let idx = data.path().join("memsearch-index/local");
    super::store::refresh(repo.path(), &idx, "then").unwrap();
    write(repo.path(), "notes/2032-09-01.md", NOTE);
    write(repo.path(), "notes/2031-01-01.md", PRIVATE);
    std::fs::remove_file(repo.path().join("works/c.md")).unwrap();
    let r = Request {
        question: "ZX997".into(),
        since: Some("2031-01-01".into()),
        path: Some("notes".into()),
        ..Default::default()
    };
    let got = lookup_with(repo.path(), Some(data.path()), &r, turn("reader"), None, |input| {
        assert!(input.works.is_empty());
        assert_eq!(input.memory.len(), 2);
        assert!(
            !input.memory.contains_key(passage_id(SCENE).as_str())
                && !input.memory.contains_key(passage_id(BOOK).as_str())
        );
        Ok(Scores {
            memory: vec![(passage_id(PRIVATE), 0.97), (passage_id(BOOK), 0.95)],
            ..Default::default()
        })
    })
    .unwrap();
    assert_eq!(got.hits[0].snippet, NOTE);
    let other = repo_with(&[("notes/other.md", NOTE)]);
    super::store::refresh(other.path(), &idx, "now").unwrap();
    let got = lookup_with(repo.path(), Some(data.path()), &r, turn("reader"), None, |_| {
        panic!("foreign index")
    })
    .unwrap();
    assert!(got.hits.iter().all(|h| h.snippet == NOTE));
    assert!(!got.status.contains("hybrid"));
}

#[test]
fn hybrid_recall_degrades_and_does_not_expose_another_speakers_log_or_unknown_markdown() {
    let mut rows = String::new();
    for (role, speaker, trace) in [
        ("user", "reader", "t1-m12"),
        ("user", "editor", "t1-m11"),
        ("agent", "reader", "t1-m10"),
        ("user", "reader", "t1-m9"),
    ] {
        rows.push_str(&format!(
            "{}\n",
            json!({"text":format!("ZX997 amber lighthouse record {trace}"),"trace":trace,"speaker":speaker,"role":role})
        ));
    }
    let repo = repo_with(&[
        ("notes/known.md", NOTE),
        ("unknown.md", NOTE),
        (CONVERSATION_LOG.rel, &rows),
    ]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let r = Request {
        question: "ZX997".into(),
        ..Default::default()
    };
    for why in ["timeout", "model_missing"] {
        let got = lookup_with(repo.path(), Some(data.path()), &r, turn("reader"), None, |_| Err(why)).unwrap();
        assert!(got.status.contains(why));
        assert_eq!(got.hits.len(), 2);
        assert!(got.hits.iter().any(|h| h.rel == "notes/known.md" && h.copies == 0));
        assert!(got.hits.iter().any(|h| h.snippet.ends_with("t1-m9")));
    }
    let got = lookup_with(repo.path(), Some(data.path()), &r, turn("unknown"), None, |_| {
        panic!("empty allowlist")
    })
    .unwrap();
    assert!(got.hits.is_empty());
    let got = lookup_with(
        repo.path(),
        Some(data.path()),
        &r,
        Audience::Turn {
            role: "reader",
            trace: "t1-m12",
            shared: &["other".into()],
        },
        None,
        |_| panic!("shared"),
    )
    .unwrap();
    assert!(got.hits.iter().all(|h| h.rel.ends_with(".jsonl")));
}

#[test]
fn hybrid_recall_cli_works_are_marked_and_kept_hits_are_filtered() {
    let repo = repo_with(&[("notes/known.md", NOTE), ("works/book.md", BOOK)]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let q = |args: &[&str]| {
        command::run(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            repo.path(),
            Some(data.path()),
            None,
        )
    };
    assert!(q(&["ZX997"]).text.contains("known.md"));
    let out = q(&["--path", "works", "--keep", "求婚"]);
    assert!(
        out.text.contains("虛構") && out.text.contains("book.md") && !out.text.contains("known.md"),
        "{out:?}"
    );
}

#[test]
fn hybrid_recall_terms_kept_fiction_and_late_literal_match() {
    let long = format!("{} ZX997", "ordinary text ".repeat(40));
    let repo = repo_with(&[("notes/long.md", &long), ("works/copy.md", &long)]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let root = repo.path();
    let r = Request {
        question: "ZX997".into(),
        path: Some("notes".into()),
        ..Default::default()
    };
    let got = lookup_with(root, Some(data.path()), &r, turn("reader"), None, |_| {
        Err("model_missing")
    })
    .unwrap();
    assert!(got.hits[0].snippet.contains("ZX997"));
    let second = Request {
        terms: vec!["ZX997".into()],
        path: Some("works".into()),
        ..Default::default()
    };
    let got = lookup_with(
        root,
        Some(data.path()),
        &second,
        Audience::Local,
        Some(&got.hits),
        |input| {
            assert_eq!(input.question, "ZX997");
            Err("model_missing")
        },
    )
    .unwrap();
    assert!(got.hits.iter().any(|h| h.rel == "works/copy.md" && !h.kept));
}

#[test]
fn hybrid_recall_rejects_ambiguous_logs_and_explicit_fences() {
    let repo = repo_with(&[
        ("notes/closed.md", &format!("owner-only\n\n{NOTE}")),
        (
            CONVERSATION_LOG.rel,
            &json!({"role":"user","speaker":"reader","trace":"g-m3","text":NOTE}).to_string(),
        ),
    ]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let r = Request {
        question: "ZX997".into(),
        ..Default::default()
    };
    for (trace, shared) in [("", vec![]), ("g-m4", vec!["second".to_string()])] {
        let got = lookup_with(
            repo.path(),
            Some(data.path()),
            &r,
            Audience::Turn {
                role: "reader",
                trace,
                shared: &shared,
            },
            None,
            |_| panic!("ineligible"),
        )
        .unwrap();
        assert!(got.hits.is_empty());
    }
}

#[test]
fn hybrid_recall_does_not_treat_a_weak_vector_as_proof() {
    let repo = repo_with(&[("notes/one.md", NOTE)]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let r = Request {
        question: "Where is the clock tower?".into(),
        ..Default::default()
    };
    let got = lookup_with(repo.path(), Some(data.path()), &r, turn("reader"), None, |_| {
        Ok(Scores {
            memory: vec![(passage_id(NOTE), 0.49)],
            ..Default::default()
        })
    })
    .unwrap();
    assert!(got.hits.is_empty());
}

#[test]
fn hybrid_recall_drops_a_file_removed_while_the_encoder_is_loading() {
    let repo = repo_with(&[("notes/list.md", NOTE)]);
    let data = tempfile::tempdir().unwrap();
    policy(data.path(), repo.path());
    let r = Request {
        question: "ZX997".into(),
        ..Default::default()
    };
    let got = lookup_with(repo.path(), Some(data.path()), &r, turn("reader"), None, |_| {
        std::fs::remove_file(repo.path().join("notes/list.md")).unwrap();
        Ok(Scores {
            memory: vec![(passage_id(NOTE), 0.98)],
            ..Default::default()
        })
    })
    .unwrap();
    assert!(got.hits.is_empty(), "a vanished source cannot be cited");
}

#[test]
fn hybrid_recall_same_leaf_directory_and_a_separate_nightly_store() {
    let tmp = tempfile::tempdir().unwrap();
    let one = tmp.path().join("a/example");
    let two = tmp.path().join("b/example");
    for p in [&one, &two] {
        std::fs::create_dir_all(p).unwrap();
        git(p, &["init", "-q"]);
        write(p, "notes/file.md", NOTE);
    }
    let data = tmp.path().join("data");
    policy(&data, &one);
    let nightly = super::store::index_dir(&data, "nightly");
    super::store::refresh(&one, &nightly, "at").unwrap();
    let bound = super::store::index_dir(&data, "local");
    write(
        &bound,
        "aug.jsonl",
        &json!({"h":passage_id(NOTE),"e":"LUMEN789"}).to_string(),
    );
    let r = Request {
        question: "LUMEN789".into(),
        ..Default::default()
    };
    let good = lookup_with(&one, Some(&data), &r, Audience::Local, None, |input| {
        assert_eq!(input.dir, bound.canonicalize().unwrap());
        assert_eq!(
            input.memory[passage_id(NOTE).as_str()].as_deref(),
            Some(&passage_id("LUMEN789")[..16])
        );
        Err("not_configured")
    })
    .unwrap();
    assert_eq!(good.enriched, 1);
    assert_eq!(good.built.as_deref(), Some("at"));
    let bad = lookup_with(&two, Some(&data), &r, Audience::Local, None, |_| {
        panic!("foreign vectors")
    })
    .unwrap();
    assert_eq!(bad.enriched, 0);
    assert!(bad.built.is_none());
    let bad = lookup_with(&two, Some(&data), &r, turn("reader"), None, |_| {
        panic!("foreign grants")
    })
    .unwrap();
    assert!(bad.hits.is_empty());
}
