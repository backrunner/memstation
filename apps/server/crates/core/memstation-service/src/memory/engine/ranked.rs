//! Local positions are meaningful only within the same source revision.
//! Keep segments as intervals so work never scales with a stored endpoint.

use crate::memory::timeline::{SourceKey, source_key};
use memstation_domain::{MemoryDocument, MemoryType};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Range {
    first: i32,
    last: i32,
}
impl Range {
    fn contains(self, seq: i32) -> bool {
        self.first <= seq && self.last >= seq
    }
    fn intersects(self, other: Range) -> bool {
        self.first <= other.last && other.first <= self.last
    }
}
fn sequence(v: &Value) -> Option<i32> {
    i32::try_from(v.as_i64()?).ok().filter(|&v| v > 0)
}
fn segment(doc: &MemoryDocument) -> Option<Range> {
    let first = sequence(doc.metadata.get("start_sequence")?)?;
    let last = sequence(doc.metadata.get("end_sequence")?)?;
    (first <= last).then_some(Range { first, last })
}

fn positions(doc: &MemoryDocument) -> Vec<Range> {
    match doc.memory_type {
        MemoryType::Segment => segment(doc).into_iter().collect(),
        MemoryType::Summary => Vec::new(),
        _ => {
            let Some(quotes) = doc.metadata.get("source_quotes").and_then(Value::as_array) else {
                return Vec::new();
            };
            let mut out: Vec<_> = quotes
                .iter()
                .filter_map(|q| {
                    let n = q.get("sequence_num").and_then(sequence).or_else(|| {
                        q.get("source_id")?
                            .as_str()?
                            .strip_prefix("msg-")?
                            .parse::<i32>()
                            .ok()
                            .filter(|&n| n > 0)
                    })?;
                    Some(Range { first: n, last: n })
                })
                .collect();
            out.sort_unstable();
            out.dedup();
            out
        }
    }
}

#[derive(Default)]
pub(super) struct TurnAnchors<'a> {
    sources: HashMap<SourceKey<'a>, Vec<(Range, f64)>>,
}
impl<'a> TurnAnchors<'a> {
    pub(super) fn record(&mut self, doc: &'a MemoryDocument, score: f64) {
        let spans = positions(doc);
        if !spans.is_empty() {
            self.sources
                .entry(source_key(doc))
                .or_default()
                .extend(spans.into_iter().map(|span| (span, score)));
        }
    }
    pub(super) fn strongest(&self, doc: &MemoryDocument) -> f64 {
        let Some(candidates) = self.sources.get(&source_key(doc)) else {
            return 0.;
        };
        let spans = positions(doc);
        if spans.is_empty() {
            return 0.;
        }
        candidates
            .iter()
            .filter_map(|&(anchor, score)| {
                spans.iter().any(|s| s.intersects(anchor)).then_some(score)
            })
            .fold(0., f64::max)
    }
}

#[derive(Default)]
struct Coverage {
    segments: Vec<Range>,
    quotes: HashMap<i32, usize>,
}
impl Coverage {
    fn add(&mut self, row: &Profile, doc: &MemoryDocument) {
        if doc.memory_type == MemoryType::Segment {
            // A partial citation cannot prove a whole message was available.
            if let Some(&span) = row.spans.first()
                && doc.source_refs.iter().all(|r| r.span.is_none())
            {
                let i = self.segments.partition_point(|s| *s < span);
                self.segments.insert(i, span);
            }
        } else {
            for span in &row.spans {
                *self.quotes.entry(span.first).or_default() += 1;
            }
        }
    }
    fn contains(&self, target: Range) -> bool {
        let mut next = target.first;
        for span in &self.segments {
            if span.first > next {
                return false;
            }
            if span.last >= target.last {
                return true;
            }
            if span.last >= next {
                next = span.last + 1;
            }
        }
        false
    }
    fn repeated(&self, seq: i32) -> bool {
        self.quotes.get(&seq).copied().unwrap_or_default()
            + self
                .segments
                .iter()
                .filter(|s| s.contains(seq))
                .take(2)
                .count()
            >= 2
    }
    fn discount(&self, row: &Profile, doc: &MemoryDocument) -> f64 {
        if row.exempt || row.spans.is_empty() {
            return 1.;
        }
        if doc.memory_type == MemoryType::Segment {
            if self.contains(row.spans[0]) {
                return 0.45;
            }
        } else if doc.valid_from.is_none() && row.spans.iter().all(|s| self.repeated(s.first)) {
            return 0.55;
        }
        1.
    }
}

struct Profile {
    source: usize,
    spans: Vec<Range>,
    aspects: Vec<usize>,
    exempt: bool,
    picked: bool,
}

/// Tokenizes a query into informative lowercase content terms for marginal aspect-coverage scoring.
fn extract_query_aspect_terms(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "about", "after", "again", "also", "are", "been", "before", "between", "both", "can",
        "could", "did", "does", "doing", "during", "each", "for", "from", "had", "has", "have",
        "having", "her", "here", "hers", "him", "his", "how", "into", "its", "just", "kind",
        "like", "make", "many", "more", "most", "much", "not", "only", "other", "our", "out",
        "over", "same", "she", "should", "some", "such", "than", "that", "the", "their", "them",
        "then", "there", "these", "they", "this", "those", "through", "under", "very", "was",
        "were", "what", "when", "where", "which", "while", "who", "whom", "whose", "why", "will",
        "with", "would", "you", "your",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.chars().count() < 3 || STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

/// Keep the five lead results. Re-evaluate only marginal coverage after each pick.
/// Source keys, text matches and eligibility stay fixed throughout the selection.
pub(super) fn select_sufficiency_top_n(
    ranked: &[MemoryDocument],
    top_n: usize,
    query: &str,
) -> Vec<MemoryDocument> {
    let has_segments = ranked.iter().any(|d| d.memory_type == MemoryType::Segment);
    let has_derived = ranked
        .iter()
        .any(|d| !matches!(d.memory_type, MemoryType::Segment | MemoryType::KeyMemory));
    let has_convs = ranked.iter().any(|d| !d.conversation_id.trim().is_empty());
    if !has_segments || !has_derived || !has_convs || ranked.len() <= top_n {
        return ranked[..ranked.len().min(top_n)].to_vec();
    }
    let terms = extract_query_aspect_terms(query);
    let mut covered = vec![false; terms.len()];
    let mut sources = HashMap::new();
    let mut records = Vec::new();
    let mut profiles: Vec<_> = ranked
        .iter()
        .map(|doc| {
            let source = *sources.entry(source_key(doc)).or_insert_with(|| {
                records.push(Coverage::default());
                records.len() - 1
            });
            let aspects = if terms.is_empty() {
                Vec::new()
            } else {
                let text = doc.content.to_ascii_lowercase();
                terms
                    .iter()
                    .enumerate()
                    .filter_map(|(i, term)| text.contains(term.as_str()).then_some(i))
                    .collect()
            };
            Profile {
                source,
                aspects,
                spans: positions(doc),
                exempt: doc.conversation_id.trim().is_empty()
                    || doc
                        .metadata
                        .get("supersedes_fact_ids")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty()),
                picked: false,
            }
        })
        .collect();
    let mut selected = Vec::with_capacity(top_n);
    while selected.len() < top_n {
        let idx = if selected.len() < 5 {
            selected.len()
        } else {
            let mut best = None;
            let mut utility = f64::NEG_INFINITY;
            for (i, (row, doc)) in profiles.iter().zip(ranked).enumerate() {
                if row.picked {
                    continue;
                }
                let base = doc.effective_score;
                if base <= 0. {
                    if best.is_none() {
                        best = Some(i);
                        utility = 0.;
                    }
                    continue;
                }
                let discount = records[row.source].discount(row, doc);
                let added = if base >= 0.30 {
                    row.aspects.iter().filter(|&&t| !covered[t]).take(2).count()
                } else {
                    0
                };
                let score = base * discount * (1.0 + 0.12 * added as f64);
                if score > utility {
                    best = Some(i);
                    utility = score;
                }
            }
            let Some(i) = best else { break };
            i
        };
        let row = &mut profiles[idx];
        let doc = &ranked[idx];
        row.picked = true;
        if !doc.conversation_id.trim().is_empty() {
            records[row.source].add(row, doc);
        }
        for &t in &row.aspects {
            covered[t] = true;
        }
        selected.push(doc.clone());
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_coverage_matches_an_exhaustive_short_window_oracle() {
        let windows: Vec<_> = (1..=8)
            .flat_map(|first| (first..=8).map(move |last| Range { first, last }))
            .collect();
        for &a in &windows {
            for &b in &windows {
                let mut segments = vec![a, b];
                segments.sort_unstable();
                let selected = Coverage {
                    segments,
                    ..Default::default()
                };
                for &target in &windows {
                    let exact =
                        (target.first..=target.last).all(|i| a.contains(i) || b.contains(i));
                    assert_eq!(selected.contains(target), exact);
                    let shared = (target.first..=target.last).any(|i| a.contains(i));
                    assert_eq!(target.intersects(a), shared);
                }
            }
        }
    }
}
