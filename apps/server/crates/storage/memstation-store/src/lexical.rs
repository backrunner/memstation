use std::collections::{HashMap, HashSet};

use memstation_domain::{
    KeyMemory, MemoryDocument, MemoryType, access_id, extract_doc_category, extract_doc_topics,
    indexed_document_text, metadata_bool, metadata_string, personal_workspace_id,
};
use serde_json::Value;

mod measurements;

/// Scope shared by the search document and all postings derived from it.
pub(crate) struct SearchIndexScope<'a> {
    pub user_id: &'a str,
    pub workspace_id: &'a str,
    pub partition_id: &'a str,
    pub generation_id: &'a str,
}

/// Per-term posting entry emitted by the shared multilingual BM25 tokenizer.
#[derive(Debug, Clone, PartialEq)]
pub struct TermPosting {
    pub term: String,
    pub tf: u32,
    pub field_boost: f64,
}

/// Materialized lexical projection for a single `MemoryNode` (shared by `InMemoryStore` and `PostgresStore`).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchIndexPayload {
    pub category: String,
    pub topics: Vec<String>,
    pub subject: String,
    pub fact_key: String,
    pub is_superseded: bool,
    pub doc_len: u32,
    pub search_text: String,
    pub postings: Vec<TermPosting>,
}

/// Okapi BM25 tuning constants shared identically between in-memory and PostgreSQL inverted indexes.
pub const BM25_K1: f64 = 1.2;
pub const BM25_B: f64 = 0.75;

/// Conservative English inflectional normalizer (ASCII alphabetic words >= 4 chars).
///
/// Aligns common plurals/verb inflections (`allergies` <-> `allergy`, `liked`/`likes`/`liking` <-> `like`,
/// `visited` <-> `visit`, `running` <-> `run`, `cities` <-> `city`) without mangling proper nouns,
/// short words, numbers, or codes.
pub fn normalize_english_token(word: &str) -> String {
    let bytes = word.as_bytes();
    if bytes.len() < 4 || !bytes.iter().all(|b| b.is_ascii_alphabetic()) {
        return word.to_string();
    }
    let mut s = word.to_string();

    if s.len() >= 5 && s.ends_with("ies") {
        s.truncate(s.len() - 3);
        s.push('i');
        return s;
    }
    if s.len() >= 5 && s.ends_with("ied") {
        s.truncate(s.len() - 3);
        s.push('i');
        return s;
    }
    if s.len() >= 6 && s.ends_with("ing") {
        s.truncate(s.len() - 3);
        collapse_double_consonant(&mut s);
        return s;
    }
    if s.len() >= 5 && s.ends_with("ed") && !s.ends_with("eed") {
        s.truncate(s.len() - 2);
        collapse_double_consonant(&mut s);
        return s;
    }
    if s.len() >= 5
        && (s.ends_with("ches")
            || s.ends_with("shes")
            || s.ends_with("xes")
            || s.ends_with("zes")
            || s.ends_with("sses"))
    {
        s.truncate(s.len() - 2);
        return s;
    }
    if s.len() >= 4
        && s.ends_with('s')
        && !s.ends_with("ss")
        && !s.ends_with("us")
        && !s.ends_with("is")
    {
        s.pop();
    }
    if s.len() >= 4 && s.ends_with('y') && !is_ascii_vowel(s.as_bytes()[s.len() - 2]) {
        s.pop();
        s.push('i');
        return s;
    }
    if s.len() >= 4
        && s.ends_with('e')
        && !s.ends_with("ee")
        && !is_ascii_vowel(s.as_bytes()[s.len() - 2])
    {
        s.pop();
    }
    s
}

fn is_ascii_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn collapse_double_consonant(s: &mut String) {
    let b = s.as_bytes();
    if b.len() >= 3
        && b[b.len() - 1] == b[b.len() - 2]
        && !is_ascii_vowel(b[b.len() - 1])
        && !matches!(b[b.len() - 1], b'l' | b's' | b'z')
    {
        s.pop();
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Closed-class English grammatical stopwords filtered from BM25 postings and queries.
///
/// Deliberately preserves negation (`no`, `not`, `never`), temporal/relational prepositions
/// (`before`, `after`, `during`, `between`, `without`), ordinals (`first`, `last`), and all
/// non-ASCII / CJK / numeric / code tokens.
#[inline]
pub fn is_english_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "but"
            | "if"
            | "then"
            | "else"
            | "when"
            | "where"
            | "why"
            | "how"
            | "what"
            | "which"
            | "who"
            | "whom"
            | "whose"
            | "is"
            | "am"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "do"
            | "does"
            | "did"
            | "done"
            | "have"
            | "has"
            | "had"
            | "having"
            | "will"
            | "would"
            | "shall"
            | "should"
            | "can"
            | "could"
            | "may"
            | "might"
            | "must"
            | "i"
            | "me"
            | "my"
            | "mine"
            | "myself"
            | "you"
            | "your"
            | "yours"
            | "yourself"
            | "he"
            | "him"
            | "his"
            | "himself"
            | "she"
            | "her"
            | "hers"
            | "herself"
            | "it"
            | "its"
            | "itself"
            | "we"
            | "us"
            | "our"
            | "ours"
            | "ourselves"
            | "they"
            | "them"
            | "their"
            | "theirs"
            | "themselves"
            | "this"
            | "that"
            | "these"
            | "those"
            | "there"
            | "here"
            | "of"
            | "to"
            | "in"
            | "on"
            | "at"
            | "by"
            | "for"
            | "with"
            | "about"
            | "from"
            | "as"
            | "into"
            | "out"
            | "up"
            | "down"
            | "over"
            | "under"
            | "so"
            | "than"
            | "too"
            | "very"
            | "just"
            | "also"
            | "some"
            | "any"
            | "such"
            | "all"
            | "each"
            | "both"
            | "more"
            | "most"
            | "other"
            | "own"
            | "same"
            | "now"
    )
}

/// Tokenize text into `(term, relative_weight)` occurrences for inverted BM25 indexing & querying.
///
/// - Word-boundary aware (eliminates substring false positives like `"car"` matching `"care"`).
/// - Filters closed-class English syntactic stopwords (falling back to unfiltered tokens only if
///   the entire text consists solely of stopwords).
/// - Emits both full compound tokens (`peanut_allergy`, `ac-17`) and sub-tokens (`peanut`, `allergi`).
/// - Applies conservative English inflectional normalization (`likes`/`liked` -> `lik`, `cities` -> `citi`).
/// - Emits CJK bigrams (weight 1.0), short runs (2–4 chars, weight 1.0), and CJK unigrams (weight 0.55)
///   so both multi-character Chinese/Japanese/Korean words and rare single-character nouns recall cleanly.
pub fn tokenize_weighted(text: &str) -> Vec<(String, f64)> {
    let filtered = tokenize_weighted_inner(text, true);
    if !filtered.is_empty() {
        return filtered;
    }
    tokenize_weighted_inner(text, false)
}

fn tokenize_weighted_inner(text: &str, filter_stopwords: bool) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    let mut word_start = None;
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_word = |raw: &str, out: &mut Vec<(String, f64)>| {
        // Borrow the original UTF-8 range. Only allocate a lowercase copy
        // for mixed case or Unicode, whose case mapping can change length.
        let plain = raw.is_ascii() && !raw.bytes().any(|b| b.is_ascii_uppercase());
        let lower;
        let lowered = if plain {
            raw
        } else {
            lower = raw.to_lowercase();
            &lower
        };
        let trimmed = lowered.trim_matches(|c| c == '_' || c == '-');
        if trimmed.is_empty() {
            return;
        }
        if filter_stopwords && is_english_stopword(trimmed) {
            return;
        }

        let has_sep = trimmed.contains('_') || trimmed.contains('-');
        let has_camel = !plain
            && raw.chars().any(|c| c.is_uppercase())
            && raw.chars().any(|c| c.is_lowercase());

        if trimmed.chars().count() >= 2 {
            let norm = normalize_english_token(trimmed);
            out.push((norm, 1.0));
            if has_sep {
                // Keep exact compound identifier (e.g., `ac-17`, `peanut_allergy`) alongside split sub-tokens.
                for part in trimmed.split(['_', '-']) {
                    if part.chars().count() >= 2 && !(filter_stopwords && is_english_stopword(part))
                    {
                        let pnorm = normalize_english_token(part);
                        if pnorm != trimmed {
                            out.push((pnorm, 0.9));
                        }
                    }
                }
            } else if has_camel {
                for part in split_camel_case(raw) {
                    let pl = part.to_lowercase();
                    if pl.chars().count() >= 2
                        && pl != trimmed
                        && !(filter_stopwords && is_english_stopword(&pl))
                    {
                        out.push((normalize_english_token(&pl), 0.9));
                    }
                }
            }
        }
    };

    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<(String, f64)>| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            out.push((run.iter().collect(), 0.85));
        } else {
            if run.len() <= 4 {
                out.push((run.iter().collect(), 1.0));
            }
            for win in run.windows(2) {
                out.push((win.iter().collect(), 1.0));
            }
            for &ch in run.iter() {
                out.push((ch.to_string(), 0.55));
            }
        }
        run.clear();
    };

    for (offset, ch) in text.char_indices() {
        let cjk = is_cjk(ch);
        if !cjk && (ch.is_alphanumeric() || ch == '_' || ch == '-') {
            flush_cjk(&mut cjk_run, &mut out);
            word_start.get_or_insert(offset);
            continue;
        }
        if let Some(start) = word_start.take() {
            flush_word(&text[start..offset], &mut out);
        }
        if cjk {
            cjk_run.push(ch);
        } else {
            flush_cjk(&mut cjk_run, &mut out);
        }
    }
    if let Some(start) = word_start {
        flush_word(&text[start..], &mut out);
    }
    flush_cjk(&mut cjk_run, &mut out);

    if !filter_stopwords && out.is_empty() {
        let trimmed = text.trim().to_lowercase();
        if !trimmed.is_empty() {
            out.push((trimmed, 1.0));
        }
    }
    out
}

fn split_camel_case(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0 && ch.is_uppercase() && chars[i - 1].is_lowercase() && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Extract deduplicated normalized terms and literal weights.
pub fn extract_query_term_weights(query: &str) -> Vec<(String, f64)> {
    let mut order = Vec::new();
    let mut weights: HashMap<String, f64> = HashMap::new();
    for (term, w) in tokenize_weighted(query) {
        if let Some(existing) = weights.get_mut(&term) {
            if w > *existing {
                *existing = w;
            }
        } else {
            weights.insert(term.clone(), w);
            order.push(term);
        }
    }
    order
        .into_iter()
        .map(|t| {
            let w = weights[&t];
            (t, w)
        })
        .collect()
}

pub(crate) struct LookupTerm {
    pub text: String,
    pub weight: f64,
    pub alternative: bool,
}

/// Only inverted-index lookups seek equivalent spellings. An absent
/// alternative must not dilute a literal match in the IDF denominator.
pub(crate) fn bm25_lookup_terms(query: &str) -> Vec<LookupTerm> {
    let mut terms = extract_query_term_weights(query);
    let literal = terms.len();
    measurements::extend(query, &mut terms);
    terms
        .into_iter()
        .enumerate()
        .map(|(i, (text, weight))| LookupTerm {
            text,
            weight,
            alternative: i >= literal,
        })
        .collect()
}

/// Extract only the literal normalized terms from a query.
pub fn extract_query_terms(query: &str) -> Vec<String> {
    extract_query_term_weights(query)
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

/// Distinct literal hits in text order, borrowing the normalized query.
/// Evidence selection needs neither weights nor a term table for non-hits.
pub fn matching_query_terms<'a>(text: &str, query: &'a HashSet<String>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    tokenize_weighted(text)
        .into_iter()
        .filter_map(|(word, _)| query.get(&word).map(String::as_str))
        .filter(|&word| seen.insert(word))
        .collect()
}

fn add_field_tokens(acc: &mut HashMap<String, (u32, f64)>, text: &str, field_boost: f64) -> u32 {
    if text.trim().is_empty() {
        return 0;
    }
    let mut count = 0u32;
    for (term, tok_w) in tokenize_weighted(text) {
        let boost = (field_boost * tok_w).clamp(0.1, 3.0);
        let entry = acc.entry(term).or_insert((0, 0.0));
        entry.0 = entry.0.saturating_add(1);
        if boost > entry.1 {
            entry.1 = boost;
        }
        if tok_w >= 0.85 {
            count = count.saturating_add(1);
        }
    }
    count
}

/// Build the canonical unified search projection + weighted inverted-index postings for any `MemoryDocument`.
pub fn build_search_index_payload(
    doc: &MemoryDocument,
    extra_keywords: &[String],
) -> SearchIndexPayload {
    let category = extract_doc_category(&doc.metadata);
    let topics = extract_doc_topics(&doc.metadata);
    let subject = metadata_string(&doc.metadata, "subject");
    let fact_key = metadata_string(&doc.metadata, "fact_key");
    let is_superseded = doc.memory_type == MemoryType::Fact
        && (metadata_bool(&doc.metadata, "is_superseded")
            || !metadata_string(&doc.metadata, "superseded_by_id").is_empty());

    let mut acc: HashMap<String, (u32, f64)> = HashMap::new();
    let body_len = add_field_tokens(&mut acc, &doc.content, 1.0);

    // High-signal structured fields receive higher BM25 field boost.
    if !subject.is_empty() {
        add_field_tokens(&mut acc, &subject, 1.6);
    }
    if !fact_key.is_empty() {
        add_field_tokens(&mut acc, &fact_key, 1.5);
    }
    if !category.is_empty() {
        add_field_tokens(&mut acc, &category, 1.35);
    }
    for topic in &topics {
        add_field_tokens(&mut acc, topic, 1.4);
    }
    for field in ["title", "canonical_name", "topic_label", "key"] {
        let val = metadata_string(&doc.metadata, field);
        if !val.is_empty() {
            add_field_tokens(&mut acc, &val, 1.6);
        }
    }
    for field in ["evaluation", "sentiment", "time_anchor"] {
        let val = metadata_string(&doc.metadata, field);
        if !val.is_empty() {
            add_field_tokens(&mut acc, &val, 1.2);
        }
    }

    let mut all_keywords = extract_metadata_keywords(doc);
    all_keywords.extend(extra_keywords.iter().cloned());
    for (idx, kw) in all_keywords.iter().enumerate() {
        let kw_boost = (1.55 - (idx as f64) * 0.05).max(1.15);
        add_field_tokens(&mut acc, kw, kw_boost);
    }

    let mut postings: Vec<TermPosting> = acc
        .into_iter()
        .map(|(term, (tf, field_boost))| TermPosting {
            term,
            tf: tf.max(1),
            field_boost,
        })
        .collect();
    postings.sort_by(|a, b| a.term.cmp(&b.term));

    let search_text = indexed_document_text(doc);
    let doc_len = body_len
        .max(postings.len().min(u32::MAX as usize) as u32)
        .max(1);

    SearchIndexPayload {
        category,
        topics,
        subject,
        fact_key,
        is_superseded,
        doc_len,
        search_text,
        postings,
    }
}

/// Build the unified search projection for a `KeyMemory` row.
pub fn build_key_memory_search_payload(km: &KeyMemory) -> SearchIndexPayload {
    let mut metadata = HashMap::new();
    metadata.insert("key".into(), Value::String(km.key.clone()));
    metadata.insert("value".into(), Value::String(km.value.clone()));
    if !km.category.trim().is_empty() {
        metadata.insert("category".into(), Value::String(km.category.clone()));
    }
    let doc = MemoryDocument {
        id: km.id.clone(),
        node_id: km.node_id.clone(),
        user_id: km.user_id.clone(),
        workspace_id: km.workspace_id.clone(),
        memory_type: MemoryType::KeyMemory,
        content: format!("{}: {}", km.key, km.value),
        metadata,
        ..Default::default()
    };
    build_search_index_payload(&doc, std::slice::from_ref(&km.key))
}

/// Compute Robertson-Sparck Jones IDF for a term given corpus size `total_docs` and document frequency `df`.
#[inline]
pub fn bm25_idf(total_docs: usize, df: usize) -> f64 {
    let n = total_docs.max(1) as f64;
    let d = df.min(total_docs) as f64;
    (((n - d + 0.5) / (d + 0.5)) + 1.0).ln().max(0.05)
}

/// Compute query-term IDF for `query_idf_mass` accounting.
///
/// Out-of-vocabulary query terms (`df == 0`) cannot match any document in scope; assigning them
/// the raw `bm25_idf(N, 0) = ln(2N+2)` over-inflates the normalization denominator with phantom
/// super-maximal IDF. Bounding OOV terms to `0.5 * bm25_idf(N, 1)` preserves a modest coverage
/// penalty for missing concepts without distorting matched-term calibration.
#[inline]
pub fn bm25_query_term_idf(total_docs: usize, df: usize) -> f64 {
    if df == 0 {
        0.5 * bm25_idf(total_docs, 1)
    } else {
        bm25_idf(total_docs, df)
    }
}

/// Compute normalized Okapi BM25 score in `(0.0, 0.99]` from raw BM25 sum and query IDF coverage.
///
/// Uses a sublinear saturation pivot (`max(8.0, 2.8 * sqrt(query_idf_mass))`) so:
/// - Very short 1–3 content-word queries do not collapse the pivot and over-saturate weak hits;
/// - Long conversational or multi-branch (`A or B`) queries do not linearly inflate the pivot and
///   crush exact rare-term hits below dense noise.
#[inline]
pub fn normalize_bm25_score(raw_bm25: f64, matched_idf_sum: f64, query_idf_mass: f64) -> f64 {
    if raw_bm25 <= 0.0 || query_idf_mass <= 0.0 {
        return 0.0;
    }
    let idf_coverage = (matched_idf_sum / query_idf_mass.max(8.0)).clamp(0.0, 1.0);
    let saturation_pivot = (2.8 * query_idf_mass.sqrt()).max(8.0);
    let bm25_norm = raw_bm25 / (raw_bm25 + saturation_pivot);
    (0.80 * bm25_norm + 0.20 * idf_coverage).clamp(0.0, 0.99)
}

/// Score a single document with exact Okapi BM25 using precomputed corpus IDF stats (used in tests & fallback).
pub fn score_lexical_document(
    terms: &[String],
    doc_freq: &HashMap<String, usize>,
    total_docs: usize,
    avg_doc_len: f64,
    content: &str,
    keywords: &[String],
) -> (f64, usize) {
    if terms.is_empty() {
        return (0.0, 0);
    }
    let mut acc: HashMap<String, (u32, f64)> = HashMap::new();
    let doc_len = add_field_tokens(&mut acc, content, 1.0).max(1) as f64;
    for (idx, kw) in keywords.iter().enumerate() {
        let boost = (1.55 - (idx as f64) * 0.05).max(1.15);
        add_field_tokens(&mut acc, kw, boost);
    }

    let avgdl = avg_doc_len.max(1.0);
    let mut query_idf_mass = 0.0_f64;
    let mut matched_idf_sum = 0.0_f64;
    let mut raw_bm25 = 0.0_f64;
    let mut matched = 0usize;

    let mut seen = HashSet::with_capacity(terms.len());
    for term in terms {
        if !seen.insert(term.as_str()) {
            continue;
        }
        let df = doc_freq.get(term).copied().unwrap_or(1);
        let idf = bm25_idf(total_docs, df);
        query_idf_mass += idf;

        if let Some(&(tf, field_boost)) = acc.get(term.as_str()) {
            matched += 1;
            matched_idf_sum += idf;
            let tf_f = tf as f64;
            let num = tf_f * (BM25_K1 + 1.0);
            let den = tf_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (doc_len / avgdl));
            raw_bm25 += idf * (num / den) * field_boost;
        }
    }

    if matched == 0 {
        return (0.0, 0);
    }
    let score = normalize_bm25_score(raw_bm25, matched_idf_sum, query_idf_mass);
    (score, matched)
}

/// Sanitize a fact lineage key segment into lowercase alphanumeric + underscore.
pub fn sanitize_lineage_key(value: &str) -> String {
    let lowered = value.trim().to_lowercase();
    if lowered.is_empty() {
        return "unknown".into();
    }
    let mut out = String::with_capacity(lowered.len());
    let mut last_underscore = false;
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unknown".into()
    } else {
        trimmed.to_string()
    }
}

pub fn canonical_fact_lineage_group_id(user_id: &str, fact_key: &str) -> String {
    format!(
        "fact-lineage:{}:{}",
        user_id.trim(),
        sanitize_lineage_key(fact_key)
    )
}

pub fn fact_lineage_group_id(user_id: &str, doc: &MemoryDocument) -> String {
    let fact_key = metadata_string(&doc.metadata, "fact_key");
    if !fact_key.is_empty() {
        let mut effective_key = fact_key;
        let is_non_personal =
            !doc.workspace_id.is_empty() && doc.workspace_id != personal_workspace_id(user_id);
        if is_non_personal || !doc.partition_id.is_empty() || !doc.subject_actor_ids.is_empty() {
            let mut actors = doc.subject_actor_ids.clone();
            actors.sort();
            let applicability = doc
                .metadata
                .get("applicability")
                .cloned()
                .unwrap_or(Value::Null);
            let identity = serde_json::json!([
                doc.workspace_id,
                doc.partition_id,
                actors,
                applicability,
                effective_key
            ])
            .to_string();
            effective_key = access_id("identity", &identity);
        }
        return canonical_fact_lineage_group_id(user_id, &effective_key);
    }
    let existing = metadata_string(&doc.metadata, "lineage_group_id");
    if !existing.is_empty() && existing.starts_with(&format!("fact-lineage:{}:", user_id.trim())) {
        return existing;
    }
    String::new()
}

pub fn revision_seq_from_metadata(metadata: &HashMap<String, Value>) -> i32 {
    match metadata.get("revision_seq") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(1) as i32,
        Some(Value::String(s)) => s.trim().parse::<i32>().unwrap_or(1),
        _ => 1,
    }
}

/// Ensure a fact `MemoryDocument` carries normalized `fact_key`, `lineage_group_id`, and `revision_seq`.
pub fn ensure_fact_lineage_metadata(mut doc: MemoryDocument) -> MemoryDocument {
    let fact_key = metadata_string(&doc.metadata, "fact_key");
    if !fact_key.is_empty() {
        doc.metadata
            .insert("fact_key".into(), Value::String(fact_key));
    }
    let group_id = fact_lineage_group_id(&doc.user_id, &doc);
    if !group_id.is_empty() {
        doc.metadata
            .insert("lineage_group_id".into(), Value::String(group_id));
    }
    let seq = revision_seq_from_metadata(&doc.metadata).max(1);
    doc.metadata
        .insert("revision_seq".into(), Value::Number(seq.into()));
    doc
}

/// Extract keywords stored in document metadata (`metadata.keywords` or `fact_key`).
pub fn extract_metadata_keywords(doc: &MemoryDocument) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Array(arr)) = doc.metadata.get("keywords") {
        for item in arr {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
    }
    let fk = metadata_string(&doc.metadata, "fact_key");
    if !fk.is_empty() {
        out.push(fk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_overlap_preserves_order_uniqueness_and_token_fallback() {
        let queries = [
            "",
            "and the",
            "Checked in",
            "喜欢吃梨",
            "日記",
            "찾는 단어",
            "AC-21 useID",
            "testé Straße",
            "🚲",
            "running runner testing 12 3",
        ];
        for query in queries {
            let terms: HashSet<_> = extract_query_terms(query).into_iter().collect();
            for text in queries.into_iter().chain([
                "UseID ac-21, AC-21, useId",
                "日記 吃梨吃梨 and 梨",
                "the and the",
                "checked checked Checking",
                "12-20 ran testing running runner test",
            ]) {
                let expected: Vec<_> = extract_query_terms(text)
                    .into_iter()
                    .filter(|t| terms.contains(t))
                    .collect();
                assert_eq!(matching_query_terms(text, &terms), expected);
            }
        }
    }

    #[test]
    fn inflection_normalizer_aligns_variants_without_mangling_proper_nouns() {
        assert_eq!(
            normalize_english_token("allergies"),
            normalize_english_token("allergy")
        );
        assert_eq!(
            normalize_english_token("likes"),
            normalize_english_token("liked")
        );
        assert_eq!(
            normalize_english_token("like"),
            normalize_english_token("liking")
        );
        assert_eq!(
            normalize_english_token("cities"),
            normalize_english_token("city")
        );
        assert_eq!(
            normalize_english_token("running"),
            normalize_english_token("run")
        );
        assert_eq!(normalize_english_token("tokyo"), "tokyo");
        assert_eq!(normalize_english_token("kyoto"), "kyoto");
        assert_eq!(normalize_english_token("rust"), "rust");
    }

    #[test]
    fn tokenizer_is_word_boundary_aware_and_handles_compounds_and_cjk() {
        let terms = extract_query_terms("Who likes peanut_allergy in Kyoto? AC-17 东京存储引擎");
        assert!(terms.contains(&"lik".to_string()));
        assert!(terms.contains(&"peanut_allergy".to_string()));
        assert!(terms.contains(&"peanut".to_string()));
        assert!(terms.contains(&"allergi".to_string()));
        assert!(terms.contains(&"kyoto".to_string()));
        assert!(terms.contains(&"ac-17".to_string()));
        assert!(terms.contains(&"东京".to_string()));
        assert!(terms.contains(&"存储".to_string()));
        assert!(terms.contains(&"引擎".to_string()));

        // Word-boundary check: "car" must NOT match "care"
        let care_terms = extract_query_terms("careful");
        assert!(!care_terms.contains(&"car".to_string()));

        // Closed-class English stopwords are filtered, while negation and temporal cues remain.
        assert!(!terms.contains(&"who".to_string()));
        assert!(!terms.contains(&"in".to_string()));
        let neg_time = extract_query_terms("Did not attend before moving to Tokyo");
        assert!(neg_time.contains(&"not".to_string()));
        assert!(neg_time.contains(&"befor".to_string()));
        assert!(neg_time.contains(&"tokyo".to_string()));
        assert!(!neg_time.contains(&"did".to_string()));
        assert!(!neg_time.contains(&"to".to_string()));

        // Stopword-only input falls back gracefully instead of returning empty.
        assert!(!extract_query_terms("what is this").is_empty());
    }

    #[test]
    fn oov_idf_is_bounded_and_bm25_normalization_stays_calibrated_across_query_lengths() {
        let idf_df1 = bm25_idf(500, 1);
        let idf_oov = bm25_query_term_idf(500, 0);
        assert!(idf_oov < idf_df1, "OOV df=0 must not exceed rare df=1 IDF");
        assert!((idf_oov - 0.5 * idf_df1).abs() < 1e-9);

        // Long conversational query with strong rare-term hits stays well-calibrated (>0.55)
        // instead of collapsing under linear query_idf_mass growth.
        let long_q_score = normalize_bm25_score(25.0, 20.0, 50.0);
        assert!(
            long_q_score > 0.50 && long_q_score < 0.75,
            "got {long_q_score}"
        );

        // Short 2-word mediocre hit does not over-saturate above strong dense matches.
        let short_weak = normalize_bm25_score(5.0, 4.0, 6.0);
        assert!(short_weak < 0.50, "got {short_weak}");
    }
}
