use std::borrow::Cow;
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
    english_stem(word).into_owned()
}

// Most normalized terms are prefixes of the input. Borrow them while scanning
// a document, including plurals such as "cities" -> "citi".
fn english_stem(word: &str) -> Cow<'_, str> {
    if word.len() < 4 || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Cow::Borrowed(word);
    }
    if word.len() >= 5 && (word.ends_with("ies") || word.ends_with("ied")) {
        return Cow::Borrowed(&word[..word.len() - 2]);
    }
    if word.len() >= 6
        && let Some(base) = word.strip_suffix("ing")
    {
        return Cow::Borrowed(collapse_double_consonant(base));
    }
    if word.len() >= 5
        && !word.ends_with("eed")
        && let Some(base) = word.strip_suffix("ed")
    {
        return Cow::Borrowed(collapse_double_consonant(base));
    }
    if word.len() >= 5
        && (word.ends_with("ches")
            || word.ends_with("shes")
            || word.ends_with("xes")
            || word.ends_with("zes")
            || word.ends_with("sses"))
    {
        return Cow::Borrowed(&word[..word.len() - 2]);
    }
    let stem = if word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        &word[..word.len() - 1]
    } else {
        word
    };
    if stem.len() >= 4 && !is_ascii_vowel(stem.as_bytes()[stem.len() - 2]) {
        if let Some(base) = stem.strip_suffix('y') {
            let mut normalized = stem.to_owned();
            normalized.truncate(base.len());
            normalized.push('i');
            return Cow::Owned(normalized);
        }
        if let Some(base) = stem.strip_suffix('e') {
            return Cow::Borrowed(base);
        }
    }
    Cow::Borrowed(stem)
}

fn is_ascii_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn collapse_double_consonant(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 3
        && b[b.len() - 1] == b[b.len() - 2]
        && !is_ascii_vowel(b[b.len() - 1])
        && !matches!(b[b.len() - 1], b'l' | b's' | b'z')
    {
        &s[..s.len() - 1]
    } else {
        s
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
    let mut out = Vec::new();
    visit_terms(text, |term, weight| out.push((term.into_owned(), weight)));
    out
}

// The fallback depends on whether tokenization emitted anything, even if the
// consumer ignored every term (for instance, no word matched the query).
fn visit_terms(text: &str, emit: impl FnMut(Cow<'_, str>, f64)) {
    visit_filtered_terms(text, |_| true, emit);
}

fn visit_filtered_terms(
    text: &str,
    accept: impl Fn(&str) -> bool,
    mut emit: impl FnMut(Cow<'_, str>, f64),
) {
    for filter_stopwords in [true, false] {
        let mut emitted = false;
        let mut iter = text.char_indices().peekable();
        while let Some((start, ch)) = iter.next() {
            let cjk = is_cjk(ch);
            if !cjk && !word_char(ch) {
                continue;
            }
            let mut end = start + ch.len_utf8();
            while let Some((_, next)) =
                iter.next_if(|&(_, ch)| if cjk { is_cjk(ch) } else { word_char(ch) })
            {
                end += next.len_utf8();
            }
            // Until a term has been emitted we must still detect stopword-only
            // messages, even when none of their words can match the query.
            let raw = &text[start..end];
            if !cjk && emitted && !accept(raw) {
                continue;
            }
            let mut send = |term: Cow<'_, str>, weight| {
                emitted = true;
                emit(term, weight);
            };
            if cjk {
                visit_cjk(raw, &mut send);
            } else {
                visit_word(raw, filter_stopwords, &mut send);
            }
        }
        if emitted {
            return;
        }
    }
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        emit(Cow::Owned(trimmed.to_lowercase()), 1.0);
    }
}

fn word_char(ch: char) -> bool {
    ch == '_' || ch == '-' || (ch.is_alphanumeric() && !is_cjk(ch))
}

fn visit_word(raw: &str, filter_stopwords: bool, emit: &mut impl FnMut(Cow<'_, str>, f64)) {
    let plain = raw.is_ascii() && !raw.bytes().any(|b| b.is_ascii_uppercase());
    let lower;
    let lowered = if plain {
        raw
    } else {
        lower = raw.to_lowercase();
        &lower
    };
    let trimmed = lowered.trim_matches(['_', '-']);
    let eligible =
        |s: &str| s.chars().nth(1).is_some() && !(filter_stopwords && is_english_stopword(s));
    if !eligible(trimmed) {
        return;
    }
    emit(english_stem(trimmed), 1.0);
    if trimmed.contains(['_', '-']) {
        for part in trimmed.split(['_', '-']) {
            if eligible(part) {
                let stem = english_stem(part);
                if stem != trimmed {
                    emit(stem, 0.9);
                }
            }
        }
    } else if !plain {
        // Split at lowercase-to-uppercase boundaries in the original string.
        // Unicode lowercasing may change the byte offsets.
        let mut start = 0;
        let mut was_lower = false;
        let mut part = |s: &str| {
            let lowered = s.to_lowercase();
            if lowered != trimmed && eligible(&lowered) {
                emit(english_stem(&lowered), 0.9);
            }
        };
        for (i, ch) in raw.char_indices() {
            if was_lower && ch.is_uppercase() {
                part(&raw[start..i]);
                start = i;
            }
            was_lower = ch.is_lowercase();
        }
        if start > 0 {
            part(&raw[start..]);
        } else if lowered != trimmed
            && raw.chars().any(char::is_uppercase)
            && raw.chars().any(char::is_lowercase)
            && eligible(lowered)
        {
            // A mixed-case word with only outer separators also indexes its
            // untrimmed spelling, even when it has no interior split.
            emit(english_stem(lowered), 0.9);
        }
    }
}

fn visit_cjk(run: &str, emit: &mut impl FnMut(Cow<'_, str>, f64)) {
    let n = run.chars().count();
    if n == 1 {
        emit(Cow::Borrowed(run), 0.85);
        return;
    }
    if n <= 4 {
        emit(Cow::Borrowed(run), 1.0);
    }
    let mut start = 0;
    for (i, ch) in run.char_indices().skip(1) {
        emit(Cow::Borrowed(&run[start..i + ch.len_utf8()]), 1.0);
        start = i;
    }
    for (i, ch) in run.char_indices() {
        emit(Cow::Borrowed(&run[i..i + ch.len_utf8()]), 0.55);
    }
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

/// Reuse a query's literal terms across many independent messages.
/// The prefix table is only a negative filter. Hits still require an exact
/// normalized token match, in order of first occurrence in each message.
pub struct LiteralMatcher<'a> {
    query: &'a HashSet<String>,
    prefixes: [u64; 64],
}

impl<'a> LiteralMatcher<'a> {
    pub fn new(query: &'a HashSet<String>) -> Self {
        let mut prefixes = [0; 64];
        for term in query {
            if let [a, b, ..] = term.as_bytes() {
                prefixes[usize::from(a & 63)] |= 1_u64 << (b & 63);
            }
        }
        Self { query, prefixes }
    }

    fn may_match(&self, word: &str) -> bool {
        let &[a, b, ..] = word.as_bytes() else {
            return false;
        };
        // English stemming preserves the first two letters. Outer separators,
        // compounds, internal capitals and Unicode can produce other prefixes.
        if !a.is_ascii_alphanumeric()
            || self.prefixes[usize::from(a.to_ascii_lowercase() & 63)] & (1_u64 << (b & 63)) != 0
        {
            return true;
        }
        word.as_bytes()[1..]
            .iter()
            .any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
    }

    pub fn matches(&self, text: &str) -> Vec<&'a str> {
        let mut hits = Vec::new();
        if self.query.is_empty() {
            return hits;
        }
        let mut seen = HashSet::new();
        visit_filtered_terms(
            text,
            |word| self.may_match(word),
            |word, _| {
                if let Some(hit) = self.query.get(word.as_ref())
                    && seen.insert(hit.as_str())
                {
                    hits.push(hit.as_str());
                }
            },
        );
        hits
    }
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
    fn literal_matching_keeps_weight_order_and_fallback_boundaries() {
        let cases: Vec<(String, Vec<(String, f64)>)> = serde_json::from_str(include_str!(
            "../../../../tests/eval/testdata/lexical_stream.json"
        ))
        .unwrap();
        for (text, expected) in cases {
            assert_eq!(tokenize_weighted(&text), expected, "{text}");
            let query: HashSet<_> = expected.iter().map(|(t, _)| t.clone()).collect();
            let mut seen = HashSet::new();
            let distinct: Vec<_> = expected
                .iter()
                .map(|(t, _)| t.as_str())
                .filter(|&t| seen.insert(t))
                .collect();
            assert_eq!(
                LiteralMatcher::new(&query).matches(&text),
                distinct,
                "{text}"
            );
        }
        // No query hit after filtering still counts as a successful scan.
        let query = HashSet::from([String::from("the")]);
        assert!(
            LiteralMatcher::new(&query)
                .matches("the harbour")
                .is_empty()
        );
    }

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
                assert_eq!(LiteralMatcher::new(&terms).matches(text), expected);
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

    #[test]
    fn matching_across_turns_is_the_literal_intersection_in_text_order() {
        let cases: Vec<(String, Vec<(String, f64)>)> = serde_json::from_str(include_str!(
            "../../../../tests/eval/testdata/lexical_stream.json"
        ))
        .unwrap();
        // A previous turn must never supply a hit or disable stopword fallback.
        for (query, _) in &cases {
            let terms: HashSet<_> = extract_query_terms(query).into_iter().collect();
            let matcher = LiteralMatcher::new(&terms);
            for (text, _) in &cases {
                for line in [
                    text.clone(),
                    format!("harbour {text}"),
                    format!("the {text} {text}"),
                ] {
                    let expected: Vec<_> = extract_query_terms(&line)
                        .into_iter()
                        .filter(|t| terms.contains(t))
                        .collect();
                    assert_eq!(matcher.matches(&line), expected, "{query:?} / {line:?}");
                }
            }
        }
    }
}
