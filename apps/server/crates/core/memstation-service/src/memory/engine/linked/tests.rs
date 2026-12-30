use super::*;
use crate::memory::evidence::{MEMORY_FOOTER, estimate_evidence_tokens};
use memstation_domain::SourceRef;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod storage;

fn sample() -> (SearchInput, MemoryDocument, MemoryDocument, Value) {
    sample_with("linked_injection")
}

fn fixture_case(name: &str) -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    fixture[name].clone()
}

fn sample_with(name: &str) -> (SearchInput, MemoryDocument, MemoryDocument, Value) {
    let case = fixture_case(name);
    let input = SearchInput {
        user_id: "actor".into(),
        workspace_id: "space".into(),
        generation_id: "live".into(),
        include_segments: true,
        query: case["query"].as_str().unwrap().into(),
        top_n: 8,
        ..Default::default()
    };
    let mut derived = MemoryDocument {
        id: "summary".into(),
        node_id: "summary-node".into(),
        user_id: input.user_id.clone(),
        workspace_id: input.workspace_id.clone(),
        generation_id: input.generation_id.clone(),
        conversation_id: "private-id".into(),
        status: "active".into(),
        revision: 1,
        memory_type: MemoryType::Summary,
        content: case["derived"].as_str().unwrap().into(),
        ..Default::default()
    };
    derived
        .metadata
        .insert("source_conversation_revision".into(), json!(4));
    let mut content = String::new();
    let mut roles = [Vec::new(), Vec::new()];
    for (i, pair) in case["turns"].as_array().unwrap().iter().enumerate() {
        let role = pair[0].as_str().unwrap();
        if i > 0 {
            content.push('\n');
        }
        let start = content.len();
        content.push_str(&format!("{role}: {}", pair[1].as_str().unwrap()));
        roles[usize::from(role == "assistant")]
            .push(json!({"sequence":i+1,"start":start,"end":content.len()}));
        derived.source_refs.push(SourceRef {
            workspace_id: input.workspace_id.clone(),
            message_id: format!("id-{i}"),
            revision: 2,
            ..Default::default()
        });
    }
    let mut raw = MemoryDocument {
        id: "segment".into(),
        node_id: "stored-origin".into(),
        content,
        memory_type: MemoryType::Segment,
        ..derived.clone()
    };
    let hash = hex::encode(Sha256::digest(raw.content.as_bytes()));
    for (key, val) in [
        ("start_sequence", json!(1)),
        (
            "end_sequence",
            case["turns"].as_array().unwrap().len().into(),
        ),
        ("user_turn_spans", json!(roles[0])),
        ("assistant_turn_spans", json!(roles[1])),
        ("message_speakers", json!({"1":1,"2":2})),
        ("message_times", json!({"1":"2024-05-01T23:07:55-07:00"})),
        ("content_hash", json!(hash)),
    ] {
        raw.metadata.insert(key.into(), val);
    }
    (input, derived, raw, case)
}

fn initial() -> String {
    format!("{}{MEMORY_FOOTER}", "Existing material. ".repeat(185))
}

#[test]
fn candidate_lengths_can_only_rule_out_a_read_with_complete_evidence() {
    use super::gateway::none_fit;
    let (_, anchor, raw, case) = sample_with("linked_space");
    let small = case["below"].as_u64().unwrap() as usize;
    let enough = case["possible"].as_u64().unwrap() as usize;
    let ids = [anchor.conversation_id.as_str()];
    let docs = std::slice::from_ref(&anchor);
    let pool = std::slice::from_ref(&raw);
    assert!(none_fit(&ids, docs, pool, small));
    assert!(!none_fit(&ids, docs, pool, enough));
    assert!(!none_fit(&ids, docs, &[], small));
    let mut incomplete = anchor.clone();
    let mut part = incomplete.source_refs[0].clone();
    part.part_index = 1;
    incomplete.source_refs.push(part);
    assert!(!none_fit(&ids, &[incomplete], pool, small));
    let mut malformed = anchor.clone();
    malformed.source_refs[0].workspace_id.push_str("-other");
    assert!(!none_fit(&ids, &[malformed], pool, small));
    let mut shown = raw.clone();
    shown.source_refs.remove(0);
    assert!(none_fit(&ids, &[anchor.clone(), shown], pool, enough));
    let mut other = anchor.clone();
    other.conversation_id.push_str("-other");
    let both = [ids[0], other.conversation_id.as_str()];
    assert!(!none_fit(
        &both,
        &[anchor.clone(), other.clone()],
        pool,
        small
    ));
    for field in [
        "content_hash",
        "source_conversation_revision",
        "start_sequence",
        "user_turn_spans",
    ] {
        let mut bad = raw.clone();
        bad.metadata.remove(field);
        assert!(!none_fit(&ids, docs, &[bad], small));
    }
    let mut missing = raw.clone();
    missing.source_refs.pop();
    let mut wrong_revision = raw.clone();
    wrong_revision.source_refs[0].revision += 1;
    let mut private = raw.clone();
    private.partition_id = "agent".into();
    let mut invalidated = raw.clone();
    invalidated.status = "source_invalidated".into();
    let mut different = raw.clone();
    different.workspace_id = "elsewhere".into();
    for bad in [missing, wrong_revision, private, invalidated, different] {
        assert!(!none_fit(&ids, docs, &[bad], small));
    }
}

#[test]
fn ruling_out_a_read_never_prevents_a_fitting_quote() {
    for name in ["linked_space", "linked_statement", "linked_injection"] {
        let (input, anchor, raw, _) = sample_with(name);
        let ids = [anchor.conversation_id.as_str()];
        let docs = std::slice::from_ref(&anchor);
        let pool = std::slice::from_ref(&raw);
        let base = initial();
        let used = estimate_evidence_tokens(&base);
        let mut skipped = 0;
        let mut appended = 0;
        for spare in 26..=used / 5 {
            let mut records = docs.to_vec();
            let mut prompt = base.clone();
            MemoryEngine::append_linked_segments(
                &input,
                &mut records,
                &mut prompt,
                used + spare,
                pool,
            )
            .unwrap();
            if super::gateway::none_fit(&ids, docs, pool, spare) {
                skipped += 1;
                assert_eq!(prompt, base);
                assert_eq!(records, docs);
            }
            appended += usize::from(prompt != base);
        }
        assert!(skipped > 0 && appended > 0, "{name}");
    }
}

#[test]
fn linked_statements_keep_an_unmatched_clarification_or_skip_the_addition() {
    let (input, mut anchor, mut raw, case) = sample_with("linked_statement");
    raw.metadata
        .insert("message_speakers".into(), case["speakers"].clone());
    let check = |anchor: &MemoryDocument, raw: &MemoryDocument, budget: usize, expected: &Value| {
        let mut rows = vec![anchor.clone()];
        let mut prompt = initial();
        MemoryEngine::append_linked_segments(
            &input,
            &mut rows,
            &mut prompt,
            budget,
            std::slice::from_ref(raw),
        )
        .unwrap();
        let n = expected.as_array().unwrap().len();
        if n == 0 {
            assert_eq!(rows, std::slice::from_ref(anchor));
            assert_eq!(prompt, initial());
        } else {
            assert_eq!(&rows[1].metadata["excerpt_sequences"], expected);
            assert_eq!(rows[1].source_refs, raw.source_refs[..n]);
            assert!(estimate_evidence_tokens(&prompt) <= budget);
        }
        for (i, pair) in case["turns"].as_array().unwrap().iter().enumerate() {
            assert_eq!(prompt.contains(pair[1].as_str().unwrap()), i < n);
        }
    };
    check(&anchor, &raw, 2048, &case["expected_positions"]);
    let mut partial = anchor.clone();
    partial.source_refs.pop();
    check(&partial, &raw, 2048, &case["incomplete_positions"]);
    check(
        &anchor,
        &raw,
        estimate_evidence_tokens(&initial()) + 56,
        &case["incomplete_positions"],
    );
    raw.metadata.remove("message_speakers");
    check(&anchor, &raw, 2048, &case["anonymous_positions"]);
    anchor.source_refs.remove(2);
    check(&anchor, &raw, 2048, &case["incomplete_positions"]);
}

#[test]
fn one_statement_across_segments_keeps_the_correct_source_for_each_part() {
    let (input, anchor, mut raw, case) = sample_with("linked_statement");
    raw.metadata
        .insert("message_speakers".into(), case["speakers"].clone());
    let part = |lo: usize, hi: usize| {
        let mut doc = raw.clone();
        doc.id.push_str(&lo.to_string());
        doc.node_id.push_str(&lo.to_string());
        doc.source_refs = raw.source_refs[lo..hi].to_vec();
        let mut spans = raw.metadata["user_turn_spans"].as_array().unwrap()[lo..hi].to_vec();
        let offset = spans[0]["start"].as_u64().unwrap();
        let end = spans.last().unwrap()["end"].as_u64().unwrap();
        doc.content = raw.content[offset as usize..end as usize].to_string();
        for span in &mut spans {
            for key in ["start", "end"] {
                span[key] = json!(span[key].as_u64().unwrap() - offset);
            }
        }
        doc.metadata.insert("user_turn_spans".into(), json!(spans));
        doc.metadata.insert("start_sequence".into(), json!(lo + 1));
        doc.metadata.insert("end_sequence".into(), json!(hi));
        doc.metadata.insert(
            "content_hash".into(),
            json!(hex::encode(Sha256::digest(doc.content.as_bytes()))),
        );
        doc
    };
    let segments = [part(2, 4), part(0, 2)];
    let mut prompt = initial();
    let mut records = vec![anchor.clone()];
    MemoryEngine::append_linked_segments(&input, &mut records, &mut prompt, 2048, &segments)
        .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[1].source_refs, anchor.source_refs[..2]);
    assert_eq!(records[2].source_refs, anchor.source_refs[2..]);
    assert_eq!(records[1].node_id, segments[1].node_id);
    assert_eq!(records[2].node_id, segments[0].node_id);
    let mut truncated = vec![anchor.clone()];
    let mut prompt = initial();
    MemoryEngine::append_linked_segments(&input, &mut truncated, &mut prompt, 2048, &segments[1..])
        .unwrap();
    assert_eq!(truncated, std::slice::from_ref(&anchor));
    assert_eq!(prompt, initial());
    let mut prompt = initial();
    let mut short = vec![anchor.clone()];
    MemoryEngine::append_linked_segments(
        &input,
        &mut short,
        &mut prompt,
        estimate_evidence_tokens(&initial()) + 56,
        &segments,
    )
    .unwrap();
    assert_eq!(short, [anchor]);
    assert_eq!(prompt, initial());
}

#[test]
fn append_only_verified_turns_inside_both_limits() {
    let (input, derived, raw, case) = sample();
    let original = initial();
    let mut prompt = original.clone();
    let mut records = vec![derived.clone()];
    MemoryEngine::append_linked_segments(
        &input,
        &mut records,
        &mut prompt,
        2048,
        std::slice::from_ref(&raw),
    )
    .unwrap();
    assert_eq!(records.len(), 1 + case["blocks"].as_u64().unwrap() as usize);
    assert_eq!(records[0], derived);
    assert_eq!(records[1].node_id, raw.node_id);
    assert_eq!(
        records[1].metadata["excerpt_sequences"],
        case["expected_positions"]
    );
    assert_eq!(
        json!(records[1].source_refs.len()),
        case["visible_messages"]
    );
    assert_eq!(records[1].source_refs, raw.source_refs);
    assert!(prompt.starts_with(original.strip_suffix(MEMORY_FOOTER).unwrap()));
    assert!(prompt.ends_with(MEMORY_FOOTER));
    for pair in case["turns"].as_array().unwrap() {
        assert!(prompt.contains(pair[1].as_str().unwrap()));
    }
    assert!(prompt.contains("2024-05-01") && prompt.contains("-07:00") && prompt.contains("C1-P2"));
    assert!(!prompt.contains(&raw.conversation_id));
    let tokens = estimate_evidence_tokens(&original);
    assert!(estimate_evidence_tokens(&prompt) <= tokens + tokens / 5);
    assert!(prompt.len() <= 2048 * 4);
    let snapshot = (records.clone(), prompt.clone());
    MemoryEngine::append_linked_segments(&input, &mut records, &mut prompt, 2048, &[raw]).unwrap();
    assert_eq!((records, prompt), snapshot);
}

#[test]
fn no_fabricated_unavailable_or_unlinked_turns() {
    for failure in 0..20 {
        let (mut input, mut derived, mut raw, _) = sample();
        let mut prompt = initial();
        let mut budget = 2048;
        match failure {
            0 => input.include_segments = false,
            1 => input.memory_types = vec![MemoryType::Fact],
            2 => derived.source_refs.clear(),
            3 => derived.status = "source_invalidated".into(),
            4 => raw.generation_id.push('!'),
            5 => raw.status = "source_invalidated".into(),
            6 => raw.user_id.push('!'),
            7 => raw.workspace_id.push('!'),
            8 => raw.partition_id = "secret".into(),
            9 => {
                raw.metadata
                    .insert("source_conversation_revision".into(), json!(5));
            }
            10 => raw.content.push('!'),
            11 => raw.source_refs[0].part_index = 1,
            12 => raw.source_refs.clear(),
            13 => raw.source_refs[1].message_id = raw.source_refs[0].message_id.clone(),
            14 => raw.metadata.get_mut("assistant_turn_spans").unwrap()[0]["start"] = json!(1),
            15 => raw.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(1),
            16 => budget = estimate_evidence_tokens(&prompt),
            17 => derived.source_refs.iter_mut().for_each(|r| r.revision += 1),
            18 => {
                raw.metadata.insert("start_sequence".into(), json!(2));
            }
            _ => {
                derived.metadata.insert("is_superseded".into(), json!(true));
            }
        }
        let mut records = vec![derived];
        let old = (records.clone(), prompt.clone());
        let _ =
            MemoryEngine::append_linked_segments(&input, &mut records, &mut prompt, budget, &[raw]);
        assert_eq!((records, prompt), old, "unsupported input {failure}");
    }
}

#[test]
fn overlapping_copies_must_agree_and_a_whole_message_needs_all_parts() {
    let (input, mut anchor, mut raw, _) = sample();
    let check = |doc: &MemoryDocument, segments: &[MemoryDocument]| {
        let mut records = vec![doc.clone()];
        let mut prompt = initial();
        MemoryEngine::append_linked_segments(&input, &mut records, &mut prompt, 2048, segments)
            .unwrap();
        records
    };
    let mut second = raw.source_refs[0].clone();
    second.part_index = 1;
    raw.source_refs.insert(1, second.clone());
    let partial = check(&anchor, std::slice::from_ref(&raw));
    assert_eq!(partial[1].metadata["excerpt_sequences"], json!([2, 3, 4]));
    assert_eq!(partial[1].source_refs, raw.source_refs[2..]);

    anchor.source_refs.insert(1, second);
    let mut copy = raw.clone();
    copy.node_id.push_str("-overlap");
    copy.id.push_str("-overlap");
    let complete = check(&anchor, &[raw.clone(), copy.clone()]);
    assert_eq!(complete.len(), 2);
    assert_eq!(complete[1].source_refs, raw.source_refs);

    copy.metadata
        .insert("message_speakers".into(), json!({"1":2,"2":2}));
    assert_eq!(check(&anchor, &[raw.clone(), copy]), vec![anchor.clone()]);
    assert_eq!(
        check(&anchor, &vec![raw; MAX_RANKED_POOL + 1]),
        vec![anchor]
    );
}
