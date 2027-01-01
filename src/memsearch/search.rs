//! One search over a passage store: which passages, in what order, shown how.

use std::collections::HashMap;

use super::rank::{self, Document};
use super::store::Store;

/// Passages each route contributes to the merge.
pub const ROUTE_DEPTH: usize = 30;
/// Passages a search prints.
pub const SHOWN: usize = 8;
/// With `--keep`: how many of the previous round stay, and the total printed.
pub const KEPT: usize = 5;
/// Total printed when the previous round is kept.
pub const SHOWN_WITH_KEPT: usize = 10;
/// Characters of a passage printed.
pub const SNIPPET_CHARS: usize = 200;

/// What to look for and where.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    /// The question, in the asker's words.
    pub question: String,
    /// Extra terms to look for as well.
    pub terms: Vec<String>,
    /// Only passages dated on or after this day (`YYYY-MM-DD`).
    pub since: Option<String>,
    /// Only passages dated on or before this day.
    pub until: Option<String>,
    /// Only files under this folder, relative to the repository.
    pub path: Option<String>,
}

impl Request {
    pub(super) fn query(&self) -> String {
        std::iter::once(self.question.as_str()).chain(self.terms.iter().map(String::as_str))
            .map(str::trim).filter(|word|!word.is_empty()).collect::<Vec<_>>().join(" ")
    }

    pub(super) fn admits(&self, rel: &str, date: &str) -> bool {
        if let Some(prefix) = &self.path {
            let prefix = prefix.trim_start_matches("./").trim_end_matches('/');
            let inside = rel.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            if !prefix.is_empty() && !inside {
                return false;
            }
        }
        if (self.since.is_some() || self.until.is_some()) && date.is_empty() {
            return false;
        }
        self.since.as_deref().is_none_or(|since| date >= since) && self.until.as_deref().is_none_or(|until| date <= until)
    }
}

/// One passage as printed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hit {
    /// Passage id.
    pub id: String,
    /// File, relative to the repository.
    pub rel: String,
    /// Line in the file.
    pub line: u32,
    /// Heading it is under, or who said it.
    pub section: String,
    /// Day it is dated, possibly empty.
    pub date: String,
    /// An excerpt of the passage, centred on a late literal match if necessary.
    pub snippet: String,
    /// Other places the same text appears.
    pub copies: usize,
    /// Carried over from the previous round.
    #[serde(default)]
    pub kept: bool,
}

/// Distinct passages of a store, ready to rank.
pub struct Corpus<'a> {
    store: &'a Store,
    /// Passage ids in first-seen order.
    ids: Vec<&'a str>,
    /// Every place each passage appears: file index, passage index.
    places: Vec<Vec<(usize, usize)>>,
    bodies: Vec<std::borrow::Cow<'a, str>>,
    extras: Vec<std::borrow::Cow<'a, str>>,
    /// For each passage, the location text of each of its places.
    place_locations: Vec<Vec<usize>>,
    locations: Vec<String>,
    /// Passages that have enrichment.
    pub enriched: usize,
}

impl<'a> Corpus<'a> {
    /// Gather the distinct passages of `store`; `enrichment` is extra text by
    /// passage id, matched by the keyword and fuzzy routes with the passage.
    pub fn new(store: &'a Store, enrichment: &'a HashMap<String, String>) -> Self {
        let mut corpus = Corpus {
            store,
            ids: Vec::new(),
            places: Vec::new(),
            bodies: Vec::new(),
            extras: Vec::new(),
            place_locations: Vec::new(),
            locations: Vec::new(),
            enriched: 0,
        };
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut location_index: HashMap<String, usize> = HashMap::new();
        for (f, file) in store.files.iter().enumerate() {
            for (p, passage) in file.passages.iter().enumerate() {
                let location = format!("{} {} {}", file.rel, file.title, passage.section).to_ascii_lowercase();
                let next = location_index.len();
                let location = *location_index.entry(location.clone()).or_insert_with(|| {
                    corpus.locations.push(location);
                    next
                });
                if let Some(&at) = seen.get(passage.id.as_str()) {
                    corpus.places[at].push((f, p));
                    corpus.place_locations[at].push(location);
                    continue;
                }
                seen.insert(&passage.id, corpus.ids.len());
                corpus.ids.push(&passage.id);
                corpus.places.push(vec![(f, p)]);
                corpus.bodies.push(rank::fold(&passage.text));
                let extra = enrichment.get(&passage.id).map(String::as_str).unwrap_or("");
                corpus.enriched += usize::from(!extra.is_empty());
                corpus.extras.push(rank::fold(extra));
                corpus.place_locations.push(vec![location]);
            }
        }
        corpus
    }

    /// Distinct passages.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// No passages at all.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(super) fn body(&self, doc: usize) -> &str {
        &self.bodies[doc]
    }

    /// Position of the passage with this id.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.ids.iter().position(|&known| known == id)
    }

    /// Passage ids in corpus order.
    pub fn ids(&self) -> &[&'a str] {
        &self.ids
    }

    /// Which places of passage `doc` `request` admits, by position in its
    /// list of places.
    fn admitted(&self, doc: usize, request: &Request) -> impl Iterator<Item = usize> + '_ {
        let request = request.clone();
        self.places[doc].iter().enumerate().filter_map(move |(k, &(f, p))| {
            let file = &self.store.files[f];
            request.admits(&file.rel, &file.passages[p].date).then_some(k)
        })
    }

    /// The place of passage `doc` that `request` admits, first in file order.
    fn place(&self, doc: usize, request: &Request) -> Option<(usize, usize)> {
        self.admitted(doc, request).next().map(|k| self.places[doc][k])
    }

    /// Rank every passage `request` admits: the three routes to `depth`, and
    /// their merge.
    pub fn rank(&self, request: &Request, depth: usize) -> Ranked {
        let question = request.query();
        // The location text of a passage is that of the places this request
        // admits: every one of them when the same text is in several files,
        // and none that a folder or date filter leaves out.
        let mut joined: Vec<String> = Vec::new();
        let mut admitted: Vec<bool> = Vec::with_capacity(self.len());
        let mut location_of: Vec<usize> = Vec::with_capacity(self.len());
        for doc in 0..self.len() {
            let mut texts: Vec<usize> = Vec::new();
            for k in self.admitted(doc, request) {
                let at = self.place_locations[doc][k];
                if !texts.contains(&at) {
                    texts.push(at);
                }
            }
            admitted.push(!texts.is_empty());
            location_of.push(match texts.as_slice() {
                [] => self.place_locations[doc][0],
                [only] => *only,
                several => {
                    joined.push(several.iter().map(|&at| self.locations[at].as_str()).collect::<Vec<_>>().join(" "));
                    self.locations.len() + joined.len() - 1
                }
            });
        }
        let documents: Vec<Document<'_>> = (0..self.len())
            .map(|doc| Document { body: [&self.bodies[doc], &self.extras[doc]], location: location_of[doc] })
            .collect();
        let locations: Vec<&str> = self.locations.iter().chain(&joined).map(String::as_str).collect();
        let scores = rank::score(&question, &documents, &locations);
        let allowed = |doc: usize| admitted[doc];
        let keyword = rank::top(&scores.keyword, depth, allowed);
        let fuzzy = rank::top(&scores.fuzzy, depth, allowed);
        let location = rank::top(&scores.location, depth, allowed);
        let merged = rank::fuse(&[
            keyword.iter().copied().take(ROUTE_DEPTH).collect(),
            fuzzy.iter().copied().take(ROUTE_DEPTH).collect(),
            location.iter().copied().take(ROUTE_DEPTH).collect(),
        ]);
        Ranked { keyword, fuzzy, location, merged }
    }

    /// Passage `doc` as it is printed for `request`.
    pub fn hit(&self, doc: usize, request: &Request) -> Option<Hit> {
        let (f, p) = self.place(doc, request)?;
        let file = &self.store.files[f];
        let passage = &file.passages[p];
        // A late literal hit should show the word that got it selected.
        let query = request.query();
        let query = rank::fold(query.trim_matches(|ch: char| !ch.is_alphanumeric()));
        let start = self.body(doc).find(query.as_ref()).map_or(0, |at| {
            let n = passage.text[..at].chars().count();
            if n + query.chars().count() <= SNIPPET_CHARS {0} else {n.saturating_sub(48)}
        });
        let mut visible = passage.text.chars().skip(start);
        let mut snippet = if start > 0 { "…".to_owned() } else { String::new() };
        snippet.extend(visible.by_ref().take(SNIPPET_CHARS));
        if visible.next().is_some() { snippet.push('…'); }
        Some(Hit {
            id: passage.id.clone(),
            rel: file.rel.clone(),
            line: passage.line,
            section: passage.section.clone(),
            date: passage.date.clone(),
            snippet,
            copies: self.admitted(doc, request).count().saturating_sub(1),
            kept: false,
        })
    }
}

/// Passage positions, best first.
pub struct Ranked {
    /// Keyword route.
    pub keyword: Vec<usize>,
    /// Fuzzy route.
    pub fuzzy: Vec<usize>,
    /// Location route.
    pub location: Vec<usize>,
    /// The three merged.
    pub merged: Vec<usize>,
}

/// The passages to print: the merge of the three routes, or — when the
/// previous round is kept — its first [`KEPT`] that are still there, then the
/// best of this round that were not among them.
pub fn select(corpus: &Corpus<'_>, request: &Request, previous: Option<&[Hit]>) -> Vec<Hit> {
    choose(corpus, request, previous, corpus.rank(request, ROUTE_DEPTH).merged)
}

pub(super) fn choose(corpus: &Corpus<'_>, request: &Request, previous: Option<&[Hit]>, order: Vec<usize>) -> Vec<Hit> {
    // Kept passages are shown as they are now: one whose text is gone, or
    // that this round's folder or date filter leaves out, is not carried over.
    let mut hits: Vec<Hit> = previous
        .unwrap_or_default()
        .iter()
        .take(KEPT)
        .filter_map(|old| corpus.hit(corpus.position(&old.id)?, request))
        .map(|hit| Hit { kept: true, ..hit })
        .collect();
    let limit = if previous.is_some() { SHOWN_WITH_KEPT } else { SHOWN };
    for doc in order {
        if hits.len() >= limit {
            break;
        }
        if let Some(hit) = corpus.hit(doc, request)
            && !hits.iter().any(|shown| shown.id == hit.id)
        {
            hits.push(hit);
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::super::store::{FileEntry, Passage};
    use super::*;

    fn passage(line: u32, section: &str, date: &str, text: &str) -> Passage {
        Passage {
            id: super::super::split::passage_id(text),
            line,
            section: section.into(),
            date: date.into(),
            text: text.into(),
        }
    }

    fn store() -> Store {
        Store {
            repo: "/r".into(),
            built: String::new(),
            files: vec![
                FileEntry {
                    rel: "notes/harbour.md".into(),
                    title: "Harbour".into(),
                    passages: vec![
                        passage(3, "Tides", "2031-04-05", "The tide table hangs by the harbour office door."),
                        passage(9, "Ferry", "2031-04-05", "The ferry leaves at noon and returns before dusk."),
                    ],
                    ..FileEntry::default()
                },
                FileEntry {
                    rel: "daily/2031-05-01.md".into(),
                    title: String::new(),
                    passages: vec![
                        passage(2, "", "2031-05-01", "The ferry leaves at noon and returns before dusk."),
                        passage(4, "", "2031-05-01", "Bought a new rope for the small boat at the market."),
                    ],
                    ..FileEntry::default()
                },
            ],
        }
    }

    fn ask(question: &str) -> Request {
        Request { question: question.into(), ..Request::default() }
    }

    #[test]
    fn identical_text_in_two_files_is_one_passage_with_a_copy_count() {
        let (store, none) = (store(), HashMap::new());
        let corpus = Corpus::new(&store, &none);
        assert_eq!(corpus.len(), 3);
        let hits = select(&corpus, &ask("when does the ferry leave"), None);
        assert_eq!(hits[0].rel, "notes/harbour.md");
        assert_eq!((hits[0].line, hits[0].section.as_str(), hits[0].copies), (9, "Ferry", 1));
        assert_eq!(hits.iter().filter(|h| h.snippet.contains("ferry")).count(), 1);
    }

    #[test]
    fn a_passage_in_several_files_is_found_by_the_name_of_any_of_them() {
        let text = "The lamp was replaced this morning by the keeper and two helpers from town.";
        let store = Store {
            repo: "/r".into(),
            built: String::new(),
            files: vec![
                FileEntry { rel: "a.md".into(), passages: vec![passage(1, "", "", text)], ..FileEntry::default() },
                FileEntry { rel: "notes/燈塔.md".into(), passages: vec![passage(7, "", "", text)], ..FileEntry::default() },
            ],
        };
        let none = HashMap::new();
        let corpus = Corpus::new(&store, &none);
        let mut request = ask("燈塔");
        let hits = select(&corpus, &request, None);
        assert_eq!((hits.len(), hits[0].rel.as_str(), hits[0].copies), (1, "a.md", 1), "{hits:?}");
        request.path = Some("notes".into());
        let hits = select(&corpus, &request, None);
        assert_eq!((hits.len(), hits[0].rel.as_str(), hits[0].line, hits[0].copies), (1, "notes/燈塔.md", 7, 0), "{hits:?}");
        // The name of a copy the filter leaves out does not count.
        request.path = Some("a.md".into());
        assert!(select(&corpus, &request, None).is_empty(), "matched by the name of a file outside the filter");
    }

    #[test]
    fn a_kept_passage_is_shown_as_it_is_now_or_not_at_all() {
        let (store, none) = (store(), HashMap::new());
        let corpus = Corpus::new(&store, &none);
        let ferry = corpus.hit(corpus.position(&store.files[0].passages[1].id).unwrap(), &Request::default()).unwrap();
        let gone = Hit { id: "no such passage".into(), ..ferry.clone() };
        let stale = Hit { line: 999, ..ferry.clone() };
        let hits = select(&corpus, &ask("rope"), Some(&[gone, stale]));
        assert_eq!((hits[0].line, hits[0].kept), (9, true), "{hits:?}");
        assert_eq!(hits.iter().filter(|h| h.kept).count(), 1);
        // This round's filter applies to what is kept too.
        let mut request = ask("rope");
        request.since = Some("2031-05-01".into());
        let hits = select(&corpus, &request, Some(std::slice::from_ref(&ferry)));
        assert!(hits.iter().all(|h| h.date == "2031-05-01"), "{hits:?}");
        assert_eq!((hits[0].rel.as_str(), hits[0].kept), ("daily/2031-05-01.md", true), "the copy inside the range is the one shown");
    }

    #[test]
    fn date_and_folder_filters_pick_the_place_that_qualifies() {
        let (store, none) = (store(), HashMap::new());
        let corpus = Corpus::new(&store, &none);
        let mut request = ask("ferry noon");
        request.since = Some("2031-05-01".into());
        let hits = select(&corpus, &request, None);
        assert_eq!((hits[0].rel.as_str(), hits[0].line), ("daily/2031-05-01.md", 2));
        assert!(hits.iter().all(|h| h.date == "2031-05-01"), "{hits:?}");

        let mut request = ask("ferry rope tide");
        request.path = Some("./notes/".into());
        let hits = select(&corpus, &request, None);
        assert!(!hits.is_empty() && hits.iter().all(|h| h.rel.starts_with("notes/")), "{hits:?}");
        request.path = Some("note".into());
        assert!(select(&corpus, &request, None).is_empty(), "a folder name is matched whole");

        let mut request = ask("ferry rope tide");
        request.until = Some("2031-04-30".into());
        assert!(select(&corpus, &request, None).iter().all(|h| h.date == "2031-04-05"));
    }

    #[test]
    fn extra_terms_are_searched_with_the_question() {
        let (store, none) = (store(), HashMap::new());
        let corpus = Corpus::new(&store, &none);
        assert!(select(&corpus, &ask("zzz"), None).is_empty());
        let mut request = ask("zzz");
        request.terms = vec!["rope".into()];
        assert_eq!(select(&corpus, &request, None)[0].line, 4);
    }

    #[test]
    fn enrichment_is_matched_but_never_printed() {
        let store = store();
        let mut extra = HashMap::new();
        extra.insert(store.files[1].passages[1].id.clone(), "mooring line purchase".to_string());
        let corpus = Corpus::new(&store, &extra);
        assert_eq!(corpus.enriched, 1);
        let hits = select(&corpus, &ask("mooring"), None);
        assert!(hits[0].snippet.starts_with("Bought a new rope"));
        assert!(hits.iter().all(|h| !h.snippet.contains("mooring")), "{hits:?}");
    }

    #[test]
    fn a_long_passage_is_cut_to_the_snippet_length() {
        let long = "潮".repeat(SNIPPET_CHARS + 50);
        let store = Store {
            repo: "/r".into(),
            built: String::new(),
            files: vec![FileEntry { rel: "a.md".into(), passages: vec![passage(1, "", "", &long)], ..FileEntry::default() }],
        };
        let none = HashMap::new();
        let corpus = Corpus::new(&store, &none);
        let hits = select(&corpus, &ask("潮潮"), None);
        assert_eq!(hits[0].snippet.chars().count(), SNIPPET_CHARS + 1);
        assert!(hits[0].snippet.ends_with('…'));
    }
}
