use std::collections::{HashMap, HashSet};

use memstation_domain::{
    FactLineage, MemoryDocument, access_id, metadata_bool, metadata_string, personal_workspace_id,
};
use serde_json::Value;

/// Extract normalized search terms (ASCII/Unicode words + CJK bigrams/unigrams) from a query.
pub fn extract_query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    let lowered = query.to_lowercase();

    let mut current = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_word = |buf: &mut String, terms: &mut Vec<String>, seen: &mut HashSet<String>| {
        if !buf.is_empty() {
            let w = std::mem::take(buf);
            if w.chars().count() >= 2 && seen.insert(w.clone()) {
                terms.push(w);
            }
        }
    };

    let flush_cjk = |run: &mut Vec<char>, terms: &mut Vec<String>, seen: &mut HashSet<String>| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            let s: String = run.iter().collect();
            if seen.insert(s.clone()) {
                terms.push(s);
            }
        } else {
            let full: String = run.iter().collect();
            if seen.insert(full.clone()) {
                terms.push(full);
            }
            for win in run.windows(2) {
                let bg: String = win.iter().collect();
                if seen.insert(bg.clone()) {
                    terms.push(bg);
                }
            }
        }
        run.clear();
    };

    for ch in lowered.chars() {
        if is_cjk(ch) {
            flush_word(&mut current, &mut terms, &mut seen);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_run, &mut terms, &mut seen);
            current.push(ch);
        } else {
            flush_word(&mut current, &mut terms, &mut seen);
            flush_cjk(&mut cjk_run, &mut terms, &mut seen);
        }
    }
    flush_word(&mut current, &mut terms, &mut seen);
    flush_cjk(&mut cjk_run, &mut terms, &mut seen);

    // Fallback for single-character queries.
    if terms.is_empty() {
        let trimmed = lowered.trim();
        if !trimmed.is_empty() {
            terms.push(trimmed.to_string());
        }
    }
    terms
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Term weight proportional to specificity (matching Go lexical weighting).
pub fn lexical_term_weight(term: &str) -> f64 {
    let len = term.chars().count();
    if len >= 8 {
        1.0
    } else if len >= 5 {
        0.85
    } else if len >= 3 {
        0.7
    } else {
        0.5
    }
}

/// Compute BM25-like + keyword coverage score for a document against query terms.
///
/// Returns `(score, matched_terms)`.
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
    let lowered_content = content.to_lowercase();
    let doc_len = lowered_content.split_whitespace().count().max(1) as f64;
    let avgdl = avg_doc_len.max(1.0);
    let k1 = 1.2_f64;
    let b = 0.75_f64;
    let n = total_docs.max(1) as f64;

    let norm_keywords: Vec<String> = keywords
        .iter()
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect();

    let mut total_weight = 0.0_f64;
    let mut bm25_sum = 0.0_f64;
    let mut matched = 0usize;

    for term in terms {
        let kw_weight = norm_keywords.iter().enumerate().find_map(|(idx, kw)| {
            if kw == term {
                Some((1.0 - (idx as f64) * 0.1).max(0.1))
            } else {
                None
            }
        });

        let tf = lowered_content.matches(term.as_str()).count();
        let hit_weight = kw_weight.or_else(|| (tf > 0).then(|| lexical_term_weight(term)));

        if let Some(w) = hit_weight {
            matched += 1;
            total_weight += w;

            let df = doc_freq.get(term).copied().unwrap_or(1) as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1);
            let effective_tf = (tf.max(1)) as f64;
            let num = effective_tf * (k1 + 1.0);
            let den = effective_tf + k1 * (1.0 - b + b * (doc_len / avgdl));
            bm25_sum += idf * (num / den) * w;
        }
    }

    if matched == 0 {
        return (0.0, 0);
    }

    let coverage = matched as f64 / terms.len() as f64;
    let bm25_norm = bm25_sum / (bm25_sum + 1.5);
    let base_score =
        (0.45 + total_weight * 0.22 + (matched.saturating_sub(1) as f64) * 0.04).min(0.95);
    let combined = (0.55 * base_score + 0.30 * bm25_norm + 0.15 * coverage).clamp(0.0, 0.99);
    (combined, matched)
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

/// Build a `FactLineage` summary from a slice of fact revisions in the same lineage group.
pub fn build_fact_lineage(mut docs: Vec<MemoryDocument>) -> FactLineage {
    if docs.is_empty() {
        return FactLineage::default();
    }
    docs.sort_by(|a, b| {
        let sa = revision_seq_from_metadata(&a.metadata);
        let sb = revision_seq_from_metadata(&b.metadata);
        sa.cmp(&sb)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let head = docs
        .iter()
        .rev()
        .find(|d| {
            !metadata_bool(&d.metadata, "is_superseded")
                && metadata_string(&d.metadata, "superseded_by_id").is_empty()
        })
        .unwrap_or_else(|| docs.last().expect("non-empty docs"));

    let superseded_alias_node_ids: Vec<String> = docs
        .iter()
        .filter(|d| d.id != head.id)
        .map(|d| d.node_id.clone())
        .collect();

    FactLineage {
        fact_key: metadata_string(&head.metadata, "fact_key"),
        lineage_group_id: metadata_string(&head.metadata, "lineage_group_id"),
        revision_seq: revision_seq_from_metadata(&head.metadata),
        generation_id: head.generation_id.clone(),
        lineage_path: docs.iter().map(|d| d.id.clone()).collect(),
        superseded_alias_node_ids,
        revision_depth: docs.len() as i32,
        current_head_id: head.id.clone(),
    }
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
