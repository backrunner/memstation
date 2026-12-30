use std::sync::Arc;

use super::*;
use crate::{
    build_conversation_segments,
    memory::user_turns::{excerpt_view, verified_spans},
};
use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage, personal_workspace_id};
use memstation_store::InMemoryStore;
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/session_anchors.json"
    ))
    .unwrap()
}

pub(super) fn segment(id: &str, texts: &[Value]) -> MemoryDocument {
    let conv = ConversationRecord {
        conversation_id: id.into(),
        user_id: "owner".into(),
        workspace_id: personal_workspace_id("owner"),
        messages: texts
            .iter()
            .enumerate()
            .map(|(i, text)| UnifiedMessage {
                role: if i == 1 {
                    MessageRole::Assistant
                } else {
                    MessageRole::User
                },
                text: text.as_str().unwrap().into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut parts = build_conversation_segments(&conv, "current", 2048, 0);
    assert_eq!(parts.len(), 1);
    let mut part = parts.pop().unwrap();
    part.metadata
        .insert("content_hash".into(), json!(part.content_hash));
    part.metadata.insert(
        "source_conversation_revision".into(),
        fixture()["revision"].clone(),
    );
    MemoryDocument {
        user_id: conv.user_id,
        workspace_id: conv.workspace_id,
        generation_id: "current".into(),
        conversation_id: conv.conversation_id,
        node_id: format!("node-{}", part.id),
        id: part.id,
        memory_type: MemoryType::Segment,
        content: part.content,
        metadata: part.metadata,
        effective_score: 0.8,
        ..Default::default()
    }
}

fn fact(source: &MemoryDocument) -> MemoryDocument {
    let mut doc = source.clone();
    doc.id = "derived".into();
    doc.node_id = "node-derived".into();
    doc.content = fixture()["derived"].as_str().unwrap().into();
    doc.memory_type = MemoryType::Fact;
    doc.metadata
        .retain(|k, _| k == "source_conversation_revision");
    doc
}

fn excerpt(raw: &MemoryDocument) -> MemoryDocument {
    let parts = verified_spans(raw)
        .into_iter()
        .map(|s| (s.sequence, &raw.content[s.start..s.end]))
        .collect();
    excerpt_view(raw, parts)
}

#[test]
fn citations_must_match_the_actual_user_turn_in_both_views() {
    let fx = fixture();
    let raw = segment("first", fx["statements"].as_array().unwrap());
    let mut doc = fact(&raw);
    let cropped = excerpt(&raw);
    for view in [&raw, &cropped] {
        let covered = |doc: &MemoryDocument| {
            is_covered_by_verbatim_window(
                doc,
                std::slice::from_ref(view),
                std::slice::from_ref(&raw),
            )
        };
        for (seq, text, shown) in [
            (1, &fx["quote"], true),
            (3, &fx["quote"], false),
            (3, &fx["statements"][2], true),
            (2, &fx["statements"][1], false),
            (1, &json!("user: The"), false),
        ] {
            doc.metadata.insert(
                "source_quotes".into(),
                json!([{"sequence_num":seq,"quote":text}]),
            );
            assert_eq!(covered(&doc), shown, "position {seq} in {}", view.id);
        }
        doc.metadata.insert(
            "source_quotes".into(),
            json!([
                {"sequence_num":1,"quote":fx["quote"]},
                {"sequence_num":3,"quote":fx["quote"]}
            ]),
        );
        assert!(!covered(&doc));
    }
}

async fn packed(docs: Vec<MemoryDocument>, cap: usize) -> Vec<MemoryDocument> {
    let input = SearchInput {
        user_id: docs[0].user_id.clone(),
        workspace_id: docs[0].workspace_id.clone(),
        generation_id: docs[0].generation_id.clone(),
        query: fixture()["query"].as_str().unwrap().into(),
        include_segments: true,
        top_n: 8,
        ..Default::default()
    };
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let (selected, text) = engine
        .pack_injection(
            &input,
            engine.now().date_naive(),
            docs.clone(),
            docs,
            cap as i32,
            true,
        )
        .await
        .unwrap();
    assert!(estimate_evidence_tokens(&text) <= cap && text.len() <= cap * 4);
    selected
}

#[tokio::test]
async fn a_new_fact_cannot_replace_the_only_segment_of_a_source() {
    let fx = fixture();
    let a = segment("first", &[fx["statements"][0].clone()]);
    let b = segment("second", &[fx["other"].clone()]);
    let raw = vec![a.clone(), b.clone()];
    let cap = estimate_evidence_tokens(&build_injection_system_prompt(&raw));
    assert_eq!(packed(raw.clone(), cap).await, raw);
    let mut c = fact(&b);
    c.conversation_id = "third".into();
    let mixed = vec![a.clone(), b.clone(), c.clone()];
    assert_eq!(packed(mixed.clone(), cap).await, raw);
    assert_eq!(packed(mixed, cap + 200).await, vec![c, a, b]);
}

#[tokio::test]
async fn a_different_revision_of_the_same_conversation_is_a_distinct_source() {
    let fx = fixture();
    let a = segment("first", &[fx["statements"][0].clone()]);
    let mut b = segment("second", &[fx["other"].clone()]);
    b.conversation_id.clone_from(&a.conversation_id);
    b.metadata
        .insert("source_conversation_revision".into(), json!(7));
    let raw = vec![a, b];
    let cap = estimate_evidence_tokens(&build_injection_system_prompt(&raw));
    let mut mixed = raw.clone();
    mixed.push(fact(&raw[0]));
    assert_eq!(packed(mixed, cap).await, raw);
}

#[test]
fn a_source_can_change_segments_but_not_scope_or_kind() {
    let fx = fixture();
    let a = segment("first", &[fx["statements"][0].clone()]);
    let before = std::slice::from_ref(&a);
    let mut b = segment("second", &[fx["other"].clone()]);
    b.conversation_id.clone_from(&a.conversation_id);
    assert!(supports_source_trade(before, std::slice::from_ref(&b), &[]));
    assert!(!supports_source_trade(before, &[fact(&a)], &[]));
    for field in [
        "user",
        "workspace",
        "generation",
        "partition",
        "revision",
        "session",
    ] {
        let mut changed = b.clone();
        match field {
            "user" => changed.user_id.push('x'),
            "workspace" => changed.workspace_id.push('x'),
            "generation" => changed.generation_id.push('x'),
            "partition" => changed.partition_id.push('x'),
            "session" => changed.conversation_id.push('x'),
            _ => {
                changed.metadata.remove("source_conversation_revision");
            }
        }
        assert!(!supports_source_trade(before, &[changed], &[]), "{field}");
    }
    for kind in [MemoryType::KeyMemory, MemoryType::Segment] {
        let mut original = a.clone();
        original.memory_type = kind;
        original.conversation_id.clear();
        let mut replacement = original.clone();
        replacement.content.push('!');
        assert!(!supports_source_trade(&[original], &[replacement], &[]));
    }
}

#[test]
fn excerpts_without_a_matching_original_cannot_prove_a_quote() {
    let fx = fixture();
    let raw = segment("first", fx["statements"].as_array().unwrap());
    let mut cropped = excerpt(&raw);
    let mut doc = fact(&raw);
    doc.metadata.insert(
        "source_quotes".into(),
        json!([{"sequence_num":1,"quote":fx["quote"]}]),
    );
    let visible = |view: &MemoryDocument, originals: &[MemoryDocument]| {
        is_covered_by_verbatim_window(&doc, std::slice::from_ref(view), originals)
    };
    assert!(!visible(&cropped, &[]));
    let mut other = raw.clone();
    other.revision += 1;
    assert!(!visible(&cropped, &[other]));
    let mut other = raw.clone();
    other.content.push('!');
    assert!(!visible(&cropped, &[other]));
    assert!(visible(&cropped, std::slice::from_ref(&raw)));
    cropped.content.push('!');
    assert!(!visible(&cropped, &[raw]));
}

#[test]
fn citation_offsets_are_message_relative_and_must_be_valid_utf8_boundaries() {
    let raw = segment("one", &[json!("借钥匙 🔑")]);
    let mut doc = fact(&raw);
    let docs = std::slice::from_ref(&raw);
    for (range, expected) in [
        (json!({"start_byte":10,"end_byte":14}), true),
        (json!({"start_byte":11,"end_byte":14}), false),
        (json!({"start_byte":10}), false),
        (json!({"start_byte":0,"end_byte":4}), false),
    ] {
        let mut quote = range;
        quote["sequence_num"] = json!(1);
        quote["quote"] = json!("🔑");
        doc.metadata.insert("source_quotes".into(), json!([quote]));
        assert_eq!(is_covered_by_verbatim_window(&doc, docs, docs), expected);
    }
}

#[test]
fn only_distinct_scoped_citations_can_justify_an_explicit_trade() {
    use memstation_domain::SourceRef;
    let fx = fixture();
    let raw = segment("first", &[fx["statements"][0].clone()]);
    let before = std::slice::from_ref(&raw);
    let mut other = segment("other", &[fx["other"].clone()]);
    let mut linked = fact(&other);
    linked.status = "active".into();
    linked
        .metadata
        .insert("source_quotes".into(), json!([fx["citation"]]));
    linked.source_refs.push(SourceRef {
        workspace_id: raw.workspace_id.clone(),
        message_id: "receipt".into(),
        revision: 1,
        part_index: 0,
        span: None,
    });
    let valid = std::slice::from_ref(&linked);
    assert!(supports_source_trade(before, valid, &[]));
    other.conversation_id = "third".into();
    assert!(!supports_source_trade(
        &[raw.clone(), other],
        &[linked.clone(), linked.clone()],
        &[]
    ));
    for bad in [
        "quote",
        "link",
        "revision",
        "position",
        "workspace",
        "issuer",
        "user",
        "generation",
        "partition",
        "status",
    ] {
        let mut invalid = linked.clone();
        match bad {
            "quote" => {
                invalid.metadata.remove("source_quotes");
            }
            "link" => invalid.source_refs.clear(),
            "revision" => {
                invalid.metadata.remove("source_conversation_revision");
            }
            "position" => {
                invalid.metadata.insert(
                    "source_quotes".into(),
                    json!([{"sequence_num":0,"quote":"bad"}]),
                );
            }
            "workspace" => invalid.workspace_id.push('x'),
            "issuer" => invalid.source_refs[0].workspace_id.push('x'),
            "user" => invalid.user_id.push('x'),
            "generation" => invalid.generation_id.push('x'),
            "partition" => invalid.partition_id.push('x'),
            _ => invalid.status = "retired".into(),
        }
        assert!(!supports_source_trade(before, &[invalid], &[]), "{bad}");
    }
}

#[test]
fn a_hydrated_turn_matches_the_cited_body_and_role_only() {
    let fx = fixture();
    let mut raw = segment("first", &[fx["statements"][0].clone()]);
    let mut doc = fact(&raw);
    doc.metadata
        .insert("source_quotes".into(), json!([fx["citation"]]));
    let covered = |doc: &MemoryDocument, source: &MemoryDocument| {
        is_covered_by_verbatim_window(doc, std::slice::from_ref(source), &[])
    };
    for role in ["user", "tool", "assistant", "system"] {
        raw.content = format!("{}: {}", role, fx["statements"][0].as_str().unwrap());
        raw.metadata.insert("source_context".into(), json!(true));
        raw.metadata.insert("role".into(), json!(role));
        assert_eq!(
            covered(&doc, &raw),
            matches!(role, "user" | "tool"),
            "{role}"
        );
    }
    raw.metadata.insert("role".into(), json!("user"));
    assert!(!covered(&doc, &raw));
    raw.content = format!("user: {}", fx["statements"][0].as_str().unwrap());
    doc.metadata
        .insert("supersedes_fact_ids".into(), json!(["previous"]));
    assert!(!covered(&doc, &raw));
}

#[test]
fn a_background_record_must_not_cause_loss_of_independent_evidence() {
    let fx = fixture();
    let raw = segment("first", &[fx["statements"][0].clone()]);
    let extra = segment("second", &[fx["other"].clone()]);
    let mut known = fact(&raw);
    known.status = "current".into();
    known.source_refs.push(memstation_domain::SourceRef {
        workspace_id: raw.workspace_id.clone(),
        message_id: "receipt".into(),
        revision: 1,
        part_index: 0,
        span: None,
    });
    known
        .metadata
        .insert("source_quotes".into(), json!([fx["citation"]]));
    let mut summary = fact(&extra);
    summary.memory_type = MemoryType::Summary;
    summary.id = "note".into();
    summary.node_id = "node-note".into();
    summary.conversation_id = "third".into();
    let prior = vec![raw.clone(), extra];
    let mut replacement = known.clone();
    replacement.metadata.remove("source_quotes");
    replacement
        .metadata
        .insert("supersession_canonicalized".into(), json!(true));
    for item in [known, replacement] {
        assert!(supports_source_trade(
            &prior,
            &[raw.clone(), item, summary.clone()],
            &[]
        ));
    }
    assert!(!supports_source_trade(
        &prior,
        &[raw.clone(), summary.clone()],
        &[]
    ));
    let mut other = segment("another", &[fx["alternative"].clone()]);
    other.conversation_id.clone_from(&raw.conversation_id);
    assert!(supports_source_trade(
        &prior,
        &[raw.clone(), other, summary.clone()],
        &[]
    ));
    summary.partition_id = "foreign".into();
    assert!(!supports_source_trade(&prior, &[raw, summary], &[]));
}

#[test]
fn matching_unverified_revisions_do_not_prove_the_source_is_the_same() {
    let fx = fixture();
    for rev in fx["unverified_revisions"].as_array().unwrap() {
        let mut raw = segment("first", fx["statements"].as_array().unwrap());
        let field = "source_conversation_revision";
        if rev.is_null() {
            raw.metadata.remove(field);
        } else {
            raw.metadata.insert(field.into(), rev.clone());
        }
        let mut doc = fact(&raw);
        doc.metadata
            .insert("source_quotes".into(), json!([fx["citation"]]));
        let cropped = excerpt(&raw);
        for view in [&raw, &cropped] {
            assert!(
                !is_covered_by_verbatim_window(
                    &doc,
                    std::slice::from_ref(view),
                    std::slice::from_ref(&raw),
                ),
                "revision {rev}"
            );
        }
    }
}

fn background(source: &MemoryDocument) -> MemoryDocument {
    let mut summary = fact(source);
    summary.memory_type = MemoryType::Summary;
    summary.content = fixture()["same_session"]["background"]
        .as_str()
        .unwrap()
        .into();
    summary
}

#[tokio::test]
async fn a_summary_cannot_evict_a_later_statement_from_the_same_session() {
    let fx = fixture();
    let case = &fx["same_session"];
    let first = segment("first", &[case["initial"].clone()]);
    let mut next = segment("next", &[case["update"].clone()]);
    next.conversation_id.clone_from(&first.conversation_id);
    let position = &case["later_position"];
    for field in ["start_sequence", "end_sequence"] {
        next.metadata.insert(field.into(), position.clone());
    }
    next.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = position.clone();
    assert_eq!(verified_spans(&next).len(), 1);
    let summary = background(&first);
    let raw = vec![first.clone(), next.clone()];
    let cap = estimate_evidence_tokens(&build_injection_system_prompt(&raw));
    assert_eq!(packed(raw.clone(), cap).await, raw);
    let mixed = vec![first.clone(), next.clone(), summary.clone()];
    let spare = case["spare_tokens"].as_u64().unwrap() as usize;
    assert_eq!(
        packed(mixed.clone(), cap + spare).await,
        vec![summary, first, next]
    );
    let selected = packed(mixed, cap).await;
    assert_eq!(selected, raw);
}

fn single_view(doc: &MemoryDocument, index: usize) -> MemoryDocument {
    let span = &verified_spans(doc)[index];
    excerpt_view(
        doc,
        vec![(span.sequence, &doc.content[span.start..span.end])],
    )
}

#[test]
fn cropping_a_segment_does_not_add_a_statement() {
    let fx = fixture();
    let raw = segment("first", fx["statements"].as_array().unwrap());
    let summary = background(&raw);
    let users = excerpt(&raw);
    let one = single_view(&raw, 0);
    let three = single_view(&raw, 1);
    assert!(!supports_source_trade(
        std::slice::from_ref(&raw),
        &[users.clone(), summary.clone()],
        std::slice::from_ref(&raw)
    ));
    assert!(!supports_source_trade(
        std::slice::from_ref(&users),
        &[three.clone(), summary.clone()],
        std::slice::from_ref(&raw)
    ));
    assert!(supports_source_trade(
        std::slice::from_ref(&one),
        &[three.clone(), summary.clone()],
        std::slice::from_ref(&raw)
    ));
    // Combining two positions already visible in separate views is not new evidence.
    let other = segment("separate", &[fx["other"].clone()]);
    let mut third = summary;
    third.conversation_id = "third".into();
    assert!(!supports_source_trade(
        &[one, three, other],
        &[users, third],
        std::slice::from_ref(&raw)
    ));
}

#[test]
fn a_subset_cannot_pay_for_losing_a_different_source() {
    let fx = fixture();
    let raw = segment("first", fx["statements"].as_array().unwrap());
    let other = segment("second", &[fx["other"].clone()]);
    let mut note = background(&raw);
    note.conversation_id = "third".into();
    let single = single_view(&raw, 0);
    assert!(!supports_source_trade(
        &[raw.clone(), other],
        &[single, note],
        std::slice::from_ref(&raw)
    ));
}

#[test]
fn a_new_excerpt_must_verify_and_add_a_position_across_overlapping_segments() {
    let fx = fixture();
    let raw = segment("first", fx["statements"].as_array().unwrap());
    let summary = background(&raw);
    let prior = [single_view(&raw, 0)];
    let mut next = single_view(&raw, 1);
    assert!(!supports_source_trade(
        &prior,
        &[next.clone(), summary.clone()],
        &[]
    ));
    next.content.push('!');
    assert!(!supports_source_trade(
        &prior,
        &[next, summary.clone()],
        std::slice::from_ref(&raw)
    ));

    let mut overlap = raw.clone();
    overlap.id = "overlap".into();
    overlap.node_id = "overlapping-node".into();
    let duplicate = single_view(&overlap, 0);
    assert!(!supports_source_trade(
        &prior,
        &[duplicate, summary],
        &[raw, overlap]
    ));
}
