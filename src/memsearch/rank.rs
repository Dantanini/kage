//! Three ways to rank passages against a question, and how they are merged.
//!
//! - **Keyword**: whole Latin words and numbers, and overlapping pairs of CJK
//!   characters, over the passage and its enrichment.
//! - **Fuzzy**: every run of two and three characters, so a near spelling or
//!   a different word boundary still matches.
//! - **Location**: keyword ranking over the passage together with its file
//!   path, file title and section heading, so a question that names where
//!   something was written finds it. Ranked on its own: put in front of the
//!   passage text of the other two it would push their best hits down.
//!
//! All three use the same BM25 scoring, computed in one pass over the
//! passages for the terms of this question only, so no term index is stored.

use std::collections::HashMap;

const K1: f32 = 1.5;
const B: f32 = 0.75;
/// Constant of reciprocal-rank fusion.
const FUSION_K: f32 = 60.0;
// Threads the counting is split over, and the fewest passages worth a thread
// of their own. Chosen: four — a search runs beside the service and its
// turns, and past four the reading of the store dominates anyway.
const MAX_THREADS: usize = 4;
const MIN_SHARE: usize = 2000;

/// What kind of character this is for the keyword tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Han, kana or hangul: tokenised as overlapping pairs.
    Cjk,
    /// Any other letter or digit, and `_`: tokenised as whole runs.
    Word,
    /// Everything else separates tokens.
    Other,
}

fn kind(c: char) -> Kind {
    match c as u32 {
        0x2E80..=0x2FDF | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
        | 0x20000..=0x323AF => Kind::Cjk,
        _ if c.is_alphanumeric() || c == '_' => Kind::Word,
        _ => Kind::Other,
    }
}

/// Call `emit` for every keyword token of `text` (already lower-cased):
/// Latin runs of at least two characters and every pair of adjacent CJK
/// characters. Returns how many there were.
pub(super) fn keyword_tokens<'a>(text: &'a str, mut emit: impl FnMut(&'a str)) -> u32 {
    let mut count = 0;
    let mut run: Option<(usize, usize)> = None; // start byte and length in characters of a Latin run
    let mut previous_cjk: Option<usize> = None;
    let close = |run: &mut Option<(usize, usize)>, end: usize, count: &mut u32, emit: &mut dyn FnMut(&'a str)| {
        if let Some((start, chars)) = run.take()
            && chars > 1
        {
            *count += 1;
            emit(&text[start..end]);
        }
    };
    for (at, c) in text.char_indices() {
        match kind(c) {
            Kind::Word => {
                previous_cjk = None;
                run = Some(run.map_or((at, 1), |(start, chars)| (start, chars + 1)));
            }
            Kind::Cjk => {
                close(&mut run, at, &mut count, &mut emit);
                if let Some(start) = previous_cjk {
                    count += 1;
                    emit(&text[start..at + c.len_utf8()]);
                }
                previous_cjk = Some(at);
            }
            Kind::Other => {
                close(&mut run, at, &mut count, &mut emit);
                previous_cjk = None;
            }
        }
    }
    close(&mut run, text.len(), &mut count, &mut emit);
    count
}

/// Call `emit` for every run of two and of three characters of `text`.
/// Returns how many there were.
fn fuzzy_tokens<'a>(text: &'a str, mut emit: impl FnMut(&'a str)) -> u32 {
    let mut count = 0;
    let mut one: Option<usize> = None; // start of the previous character
    let mut two: Option<usize> = None; // start of the one before it
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        if let Some(start) = one {
            count += 1;
            emit(&text[start..end]);
        }
        if let Some(start) = two {
            count += 1;
            emit(&text[start..end]);
        }
        two = one;
        one = Some(at);
    }
    count
}

/// Lower-case ASCII letters; other scripts are compared as written.
pub fn fold(text: &str) -> std::borrow::Cow<'_, str> {
    if text.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(text.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// The distinct terms of one question for one tokeniser, with how often each
/// occurs, and a filter on the first character so most of a passage is
/// skipped without a lookup.
struct Terms {
    index: HashMap<String, usize>,
    weight: Vec<f32>,
    first: Vec<u64>,
}

impl Terms {
    fn new(tokens: Vec<&str>) -> Self {
        let mut terms = Terms { index: HashMap::new(), weight: Vec::new(), first: vec![0; 1024] };
        for token in tokens {
            match terms.index.get(token) {
                Some(&at) => terms.weight[at] += 1.0,
                None => {
                    terms.index.insert(token.to_string(), terms.weight.len());
                    terms.weight.push(1.0);
                    let slot = Self::slot(token);
                    terms.first[slot / 64] |= 1 << (slot % 64);
                }
            }
        }
        terms
    }

    fn slot(token: &str) -> usize {
        token.chars().next().map_or(0, |c| c as usize & 0xFFFF)
    }

    #[inline]
    fn find(&self, token: &str) -> Option<usize> {
        let slot = Self::slot(token);
        if self.first[slot / 64] & (1 << (slot % 64)) == 0 {
            return None;
        }
        self.index.get(token).copied()
    }

    fn len(&self) -> usize {
        self.weight.len()
    }
}

/// Term counts of one route, gathered passage by passage.
struct Route {
    lengths: Vec<u32>,
    hits: Vec<(u32, u16, u16)>,
    documents_with: Vec<u32>,
}

impl Route {
    fn new(terms: usize) -> Self {
        Route { lengths: Vec::new(), hits: Vec::new(), documents_with: vec![0; terms] }
    }

    fn push(&mut self, length: u32, counts: &[u16]) {
        let doc = self.lengths.len() as u32;
        self.lengths.push(length);
        for (term, &count) in counts.iter().enumerate() {
            if count > 0 {
                self.hits.push((doc, term as u16, count));
                self.documents_with[term] += 1;
            }
        }
    }

    /// Add the passages of `next` after the ones already here.
    fn append(&mut self, next: Route) {
        let offset = self.lengths.len() as u32;
        self.lengths.extend(next.lengths);
        self.hits.extend(next.hits.into_iter().map(|(doc, term, count)| (doc + offset, term, count)));
        for (total, more) in self.documents_with.iter_mut().zip(next.documents_with) {
            *total += more;
        }
    }

    fn scores(&self, weight: &[f32]) -> Vec<f32> {
        let n = self.lengths.len();
        let mut scores = vec![0.0f32; n];
        if n == 0 {
            return scores;
        }
        let average = (self.lengths.iter().map(|&l| l as f64).sum::<f64>() / n as f64).max(1.0) as f32;
        let idf: Vec<f32> = self
            .documents_with
            .iter()
            .map(|&df| (1.0 + (n as f32 - df as f32 + 0.5) / (df as f32 + 0.5)).ln())
            .collect();
        for &(doc, term, count) in &self.hits {
            let tf = count as f32;
            let norm = K1 * (1.0 - B + B * self.lengths[doc as usize] as f32 / average);
            scores[doc as usize] += weight[term as usize] * idf[term as usize] * tf * (K1 + 1.0) / (tf + norm);
        }
        scores
    }
}

/// One passage as the ranking sees it.
pub struct Document<'a> {
    /// Passage text followed by its enrichment, lower-cased.
    pub body: [&'a str; 2],
    /// Which entry of the location texts it belongs to.
    pub location: usize,
}

/// Scores of every passage on each route; zero means no term matched.
pub struct Scores {
    /// Keyword route.
    pub keyword: Vec<f32>,
    /// Fuzzy route.
    pub fuzzy: Vec<f32>,
    /// Location route.
    pub location: Vec<f32>,
}

/// Score `documents` against `question`. `locations` are the lower-cased
/// path, title and heading texts the documents point into.
pub fn score(question: &str, documents: &[Document<'_>], locations: &[&str]) -> Scores {
    let question = fold(question);
    let mut tokens = Vec::new();
    keyword_tokens(&question, |t| tokens.push(t));
    let keyword = Terms::new(tokens);
    let mut tokens = Vec::new();
    fuzzy_tokens(&question, |t| tokens.push(t));
    let fuzzy = Terms::new(tokens);

    // Location texts repeat across many passages: count each once.
    let mut location_counts: Vec<(u32, Vec<u16>)> = Vec::with_capacity(locations.len());
    for text in locations {
        let mut counts = vec![0u16; keyword.len()];
        let length = keyword_tokens(text, |t| {
            if let Some(at) = keyword.find(t) {
                counts[at] = counts[at].saturating_add(1);
            }
        });
        location_counts.push((length, counts));
    }

    // The counting is the whole cost of a search and every passage is
    // independent, so it is split over a few threads.
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_THREADS);
    let share = documents.len().div_ceil(threads).max(MIN_SHARE);
    let (keyword_terms, fuzzy_terms, per_location) = (&keyword, &fuzzy, &location_counts);
    let counted: Vec<[Route; 3]> = std::thread::scope(|scope| {
        let workers: Vec<_> = documents
            .chunks(share)
            .map(|part| scope.spawn(move || count(part, keyword_terms, fuzzy_terms, per_location)))
            .collect();
        workers.into_iter().map(|worker| worker.join().expect("counting does not panic")).collect()
    });
    let mut keyword_route = Route::new(keyword.len());
    let mut fuzzy_route = Route::new(fuzzy.len());
    let mut location_route = Route::new(keyword.len());
    for [k, f, l] in counted {
        keyword_route.append(k);
        fuzzy_route.append(f);
        location_route.append(l);
    }
    Scores {
        keyword: keyword_route.scores(&keyword.weight),
        fuzzy: fuzzy_route.scores(&fuzzy.weight),
        location: location_route.scores(&keyword.weight),
    }
}

/// Term counts of `documents` on the three routes: keyword, fuzzy, location.
fn count(documents: &[Document<'_>], keyword: &Terms, fuzzy: &Terms, location_counts: &[(u32, Vec<u16>)]) -> [Route; 3] {
    let mut keyword_route = Route::new(keyword.len());
    let mut fuzzy_route = Route::new(fuzzy.len());
    let mut location_route = Route::new(keyword.len());
    let mut keyword_counts = vec![0u16; keyword.len()];
    let mut fuzzy_counts = vec![0u16; fuzzy.len()];
    for document in documents {
        keyword_counts.fill(0);
        fuzzy_counts.fill(0);
        let (mut keyword_length, mut fuzzy_length) = (0, 0);
        for part in document.body {
            keyword_length += keyword_tokens(part, |t| {
                if let Some(at) = keyword.find(t) {
                    keyword_counts[at] = keyword_counts[at].saturating_add(1);
                }
            });
            fuzzy_length += fuzzy_tokens(part, |t| {
                if let Some(at) = fuzzy.find(t) {
                    fuzzy_counts[at] = fuzzy_counts[at].saturating_add(1);
                }
            });
        }
        keyword_route.push(keyword_length, &keyword_counts);
        fuzzy_route.push(fuzzy_length, &fuzzy_counts);
        if let Some((length, counts)) = location_counts.get(document.location) {
            for (total, &extra) in keyword_counts.iter_mut().zip(counts) {
                *total = total.saturating_add(extra);
            }
            keyword_length += length;
        }
        location_route.push(keyword_length, &keyword_counts);
    }
    [keyword_route, fuzzy_route, location_route]
}

/// Passages with a score above zero for which `allowed` holds, best first,
/// at most `depth`. Equal scores keep passage order.
pub fn top(scores: &[f32], depth: usize, allowed: impl Fn(usize) -> bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..scores.len()).filter(|&i| scores[i] > 0.0 && allowed(i)).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    order.truncate(depth);
    order
}

/// Merge ranked lists by reciprocal rank: a passage high on several lists
/// beats one that is first on a single list. Best first.
pub fn fuse(lists: &[Vec<usize>]) -> Vec<usize> {
    let mut merged: HashMap<usize, (f32, usize)> = HashMap::new();
    for list in lists {
        for (rank, &doc) in list.iter().enumerate() {
            let entry = merged.entry(doc).or_insert((0.0, usize::MAX));
            entry.0 += 1.0 / (FUSION_K + rank as f32 + 1.0);
            entry.1 = entry.1.min(rank);
        }
    }
    let mut order: Vec<(usize, (f32, usize))> = merged.into_iter().collect();
    order.sort_by(|a, b| b.1.0.total_cmp(&a.1.0).then(a.1.1.cmp(&b.1.1)).then(a.0.cmp(&b.0)));
    order.into_iter().map(|(doc, _)| doc).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keywords(text: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let n = keyword_tokens(text, |t| out.push(t));
        assert_eq!(n as usize, out.len());
        out
    }

    #[test]
    fn keyword_tokens_are_latin_runs_and_cjk_pairs() {
        assert_eq!(keywords("tide table v2 a"), vec!["tide", "table", "v2"]);
        assert_eq!(keywords("潮汐表在港口"), vec!["潮汐", "汐表", "表在", "在港", "港口"]);
        assert_eq!(keywords("用kage查潮汐，好"), vec!["kage", "查潮", "潮汐"], "a lone CJK character is no token");
        assert_eq!(keywords("snake_case 3.14"), vec!["snake_case", "14"]);
    }

    #[test]
    fn fuzzy_tokens_are_every_two_and_three_characters() {
        let mut out = Vec::new();
        let n = fuzzy_tokens("潮汐ab", |t| out.push(t));
        assert_eq!(out, vec!["潮汐", "汐a", "潮汐a", "ab", "汐ab"]);
        assert_eq!(n, 5);
        assert_eq!(fuzzy_tokens("a", |_| ()), 0);
    }

    fn rank<'a>(question: &str, bodies: &'a [(&'a str, &'a str, usize)], locations: &[&str]) -> Scores {
        let documents: Vec<Document<'a>> =
            bodies.iter().map(|&(text, extra, location)| Document { body: [text, extra], location }).collect();
        score(question, &documents, locations)
    }

    #[test]
    fn a_rarer_term_outranks_a_common_one_and_unmatched_passages_score_zero() {
        let bodies = [
            ("the ferry leaves the harbour at noon", "", 0),
            ("the lighthouse keeper logs the ferry and the weather", "", 0),
            ("the weather log is kept in the office", "", 0),
            ("nothing in common", "", 0),
        ];
        let scores = rank("Lighthouse ferry", &bodies, &[""]);
        assert_eq!(top(&scores.keyword, 10, |_| true), vec![1, 0]);
        assert_eq!(scores.keyword[3], 0.0);
        assert!(scores.fuzzy[1] > scores.fuzzy[0]);
    }

    #[test]
    fn the_fuzzy_route_finds_a_near_spelling_the_keyword_route_misses() {
        let bodies = [("the lighthouse keeper", "", 0), ("a ferry timetable", "", 0)];
        let scores = rank("lighthuose", &bodies, &[""]);
        assert!(top(&scores.keyword, 10, |_| true).is_empty());
        assert_eq!(top(&scores.fuzzy, 10, |_| true), vec![0]);
    }

    #[test]
    fn enrichment_counts_toward_keyword_and_fuzzy() {
        let bodies = [("渡輪中午離開港口", "船班時刻 幾點開船", 0), ("燈塔管理員記錄天氣", "", 0)];
        let scores = rank("幾點開船", &bodies, &[""]);
        assert_eq!(top(&scores.keyword, 10, |_| true), vec![0]);
        assert_eq!(top(&scores.fuzzy, 10, |_| true), vec![0]);
    }

    #[test]
    fn the_location_route_ranks_by_path_title_and_heading_too() {
        let bodies = [("opening hours are nine to five", "", 0), ("opening hours are ten to four", "", 1)];
        let scores = rank("museum opening hours", &bodies, &["notes/harbour.md harbour office", "notes/museum.md museum"]);
        assert_eq!(top(&scores.location, 10, |_| true)[0], 1);
        assert!((scores.keyword[0] - scores.keyword[1]).abs() < 1e-6, "the text alone cannot tell them apart");
    }

    #[test]
    fn many_passages_score_the_same_as_when_counted_one_at_a_time() {
        // Enough passages to be split over several threads.
        let texts: Vec<String> = (0..MIN_SHARE * 3 + 7)
            .map(|i| format!("passage {i} mentions the ferry {} and the tide table {}", i % 7, i % 11))
            .collect();
        let documents: Vec<Document<'_>> =
            texts.iter().enumerate().map(|(i, t)| Document { body: [t.as_str(), ""], location: i % 2 }).collect();
        let locations = ["notes/ferry.md", "notes/tide.md"];
        let all = score("ferry 3 tide table", &documents, &locations);
        let keyword = Terms::new({
            let mut tokens = Vec::new();
            keyword_tokens("ferry 3 tide table", |t| tokens.push(t));
            tokens
        });
        let fuzzy = Terms::new({
            let mut tokens = Vec::new();
            fuzzy_tokens("ferry 3 tide table", |t| tokens.push(t));
            tokens
        });
        let location_counts: Vec<(u32, Vec<u16>)> = locations
            .iter()
            .map(|text| {
                let mut counts = vec![0u16; keyword.len()];
                let length = keyword_tokens(text, |t| {
                    if let Some(at) = keyword.find(t) {
                        counts[at] += 1;
                    }
                });
                (length, counts)
            })
            .collect();
        let [k, f, l] = count(&documents, &keyword, &fuzzy, &location_counts);
        assert_eq!(all.keyword, k.scores(&keyword.weight));
        assert_eq!(all.fuzzy, f.scores(&fuzzy.weight));
        assert_eq!(all.location, l.scores(&keyword.weight));
        assert!(all.location[1] > all.keyword[1], "the path counts on the location route");
    }

    #[test]
    fn top_respects_the_filter_and_the_depth() {
        let scores = [0.5, 0.0, 0.9, 0.7];
        assert_eq!(top(&scores, 2, |_| true), vec![2, 3]);
        assert_eq!(top(&scores, 5, |i| i != 2), vec![3, 0]);
    }

    #[test]
    fn fusion_prefers_a_passage_ranked_well_on_several_lists() {
        let merged = fuse(&[vec![1, 2, 3], vec![2, 4], vec![5, 2]]);
        assert_eq!(merged[0], 2);
        assert_eq!(merged.len(), 5);
        assert!(merged.iter().position(|&d| d == 1) < merged.iter().position(|&d| d == 3));
    }
}
