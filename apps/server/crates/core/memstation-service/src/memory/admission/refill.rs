use super::anchors::segment;
use super::*;
use crate::memory::evidence::{MEMORY_FOOTER, MEMORY_READING_GUIDANCE};
use crate::memory::user_turns::{MAX_SUPPLEMENT_BYTES, refill_user_turns};
use memstation_domain::SourceRef;
use memstation_store::InMemoryStore;
use serde_json::{Value, json};
use std::sync::Arc;

fn fixture() -> Value {
    let data: Value = serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    data["refill"].clone()
}

fn source(id: &str, texts: &[Value]) -> MemoryDocument {
    let mut doc = segment(id, texts);
    doc.status = "active".into();
    doc.source_refs = (1..=texts.len())
        .map(|n| SourceRef {
            message_id: format!("{id}-{n}"),
            workspace_id: doc.workspace_id.clone(),
            revision: 1,
            part_index: 0,
            span: None,
        })
        .collect();
    doc
}

fn query(doc: &MemoryDocument) -> SearchInput {
    SearchInput {
        user_id: doc.user_id.clone(),
        workspace_id: doc.workspace_id.clone(),
        generation_id: doc.generation_id.clone(),
        include_segments: true,
        query: fixture()["query"].as_str().unwrap().into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn full_first_pass_keeps_its_sources_and_uses_the_larger_window() {
    let f = fixture();
    let head = source("primary", &[f["primary"].clone()]);
    let input = query(&head);
    let budget = f["window"].as_u64().unwrap() as usize;
    let count = f["sources"].as_u64().unwrap() as usize;
    let padding = "x".repeat(f["padding"].as_u64().unwrap() as usize);
    let text = json!(format!("{} {padding}", f["additional"].as_str().unwrap()));
    let pool: Vec<_> = (0..count)
        .map(|n| source(&format!("record-{n}"), std::slice::from_ref(&text)))
        .collect();
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let (first, before) = engine
        .pack_primary(&input, &pool, vec![head.clone()], budget, true)
        .await
        .unwrap();
    assert!(first.len() > 1 && first.len() < count + 1);
    let (records, prompt) = engine
        .pack_injection(
            &input,
            engine.now().date_naive(),
            pool,
            vec![head],
            budget as i32,
            true,
        )
        .await
        .unwrap();
    assert!(records.starts_with(&first));
    assert_eq!(records.len(), count + 1);
    let suffix = format!("\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}");
    assert!(prompt.starts_with(before.strip_suffix(&suffix).unwrap()));
    assert!(prompt.ends_with(&suffix));
    assert_eq!(prompt.matches(text.as_str().unwrap()).count(), count);
    assert!(prompt.len() > MAX_SUPPLEMENT_BYTES);
    assert!(estimate_evidence_tokens(&prompt) <= budget && prompt.len() <= budget * 4);
    let ids: HashSet<_> = records
        .iter()
        .map(|d| &d.source_refs[0].message_id)
        .collect();
    assert_eq!(ids.len(), records.len());
}

#[test]
fn refill_preserves_layout_sources_and_checks_each_limit() {
    let f = fixture();
    let head = source("head", &[f["primary"].clone()]);
    let input = query(&head);
    let more = source(
        "second",
        &[
            f["additional"].clone(),
            f["reply"].clone(),
            f["unrelated"].clone(),
        ],
    );
    let pool = [head.clone(), more.clone()];
    for render in [build_injection_system_prompt, build_evidence_system_prompt] {
        let original = render(std::slice::from_ref(&head));
        let run = |opts: EvidenceOptions| {
            let mut records = vec![head.clone()];
            let mut text = original.clone();
            refill_user_turns(&input, &pool, &mut records, &mut text, &opts);
            (records, text)
        };
        let (records, text) = run(limits(2048));
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].source_refs, more.source_refs[..1]);
        assert_eq!(records[1].metadata["excerpt_sequences"], json!([1]));
        assert!(text.contains(f["additional"].as_str().unwrap()));
        assert!(!text.contains(f["unrelated"].as_str().unwrap()));
        assert!(!text.contains(f["reply"].as_str().unwrap()));
        assert_eq!(text.matches(f["primary"].as_str().unwrap()).count(), 1);
        let exact = EvidenceOptions {
            max_bytes: text.len(),
            max_estimated_tokens: estimate_evidence_tokens(&text),
            ..Default::default()
        };
        assert_eq!(run(exact.clone()), (records, text));
        for opts in [
            EvidenceOptions {
                max_bytes: exact.max_bytes - 1,
                ..exact.clone()
            },
            EvidenceOptions {
                max_estimated_tokens: exact.max_estimated_tokens - 1,
                ..exact.clone()
            },
        ] {
            assert_eq!(run(opts), (vec![head.clone()], original.clone()));
        }
    }
}

#[test]
fn refill_rejects_stale_unauthorized_and_already_visible_sources() {
    let f = fixture();
    let head = source("head", &[f["primary"].clone()]);
    let more = source("next", &[f["additional"].clone()]);
    let original = build_injection_system_prompt(std::slice::from_ref(&head));
    for case in [
        "denied",
        "filtered",
        "scope",
        "partition",
        "generation",
        "bad-link",
        "duplicate",
        "revision",
        "modified",
        "superseded",
        "status",
        "score",
        "query",
    ] {
        let mut input = query(&head);
        let mut candidate = more.clone();
        match case {
            "denied" => input.include_segments = false,
            "filtered" => input.topics.push("restricted".into()),
            "scope" => candidate.workspace_id.push('x'),
            "partition" => candidate.partition_id = "other".into(),
            "generation" => candidate.generation_id = "old".into(),
            "bad-link" => candidate.source_refs[0].revision = 0,
            "duplicate" => candidate.source_refs.clone_from(&head.source_refs),
            "revision" => {
                candidate.metadata.remove("source_conversation_revision");
            }
            "modified" => candidate.content.push('x'),
            "superseded" => {
                candidate
                    .metadata
                    .insert("is_superseded".into(), json!(true));
            }
            "status" => candidate.status = "archived".into(),
            "score" => candidate.effective_score = 0.0,
            "query" => input.query.clear(),
            _ => unreachable!(),
        }
        let mut records = vec![head.clone()];
        let mut text = original.clone();
        refill_user_turns(&input, &[candidate], &mut records, &mut text, &limits(2048));
        assert_eq!(records.as_slice(), std::slice::from_ref(&head), "{case}");
        assert_eq!(text, original, "{case}");
    }
}

#[test]
fn refill_rejects_ambiguous_message_ids_and_conflicting_revisions() {
    let f = fixture();
    let head = source("head", &[f["primary"].clone()]);
    let input = query(&head);
    let mut stale = source("stale", &[f["additional"].clone()]);
    stale.conversation_id.clone_from(&head.conversation_id);
    let rev = head.metadata["source_conversation_revision"]
        .as_i64()
        .unwrap();
    stale
        .metadata
        .insert("source_conversation_revision".into(), json!(rev + 1));
    let first = source("first", &[f["additional"].clone()]);
    let mut conflict = source("conflict", &[f["additional"].clone()]);
    conflict.source_refs.clone_from(&first.source_refs);
    let mut records = vec![head.clone()];
    let mut text = build_injection_system_prompt(&records);
    let before = text.clone();
    refill_user_turns(
        &input,
        &[stale, first, conflict],
        &mut records,
        &mut text,
        &limits(2048),
    );
    assert_eq!(records, [head]);
    assert_eq!(text, before);
}

#[test]
fn refill_keeps_unseen_positions_of_an_overlapping_segment() {
    let f = fixture();
    let full = source(
        "overlap",
        &[
            f["primary"].clone(),
            f["reply"].clone(),
            f["additional"].clone(),
        ],
    );
    let mut head = source("head", &[f["primary"].clone()]);
    head.conversation_id.clone_from(&full.conversation_id);
    head.source_refs[0].clone_from(&full.source_refs[0]);
    let input = query(&head);
    let mut records = vec![head.clone()];
    let mut text = build_injection_system_prompt(&records);
    refill_user_turns(
        &input,
        std::slice::from_ref(&full),
        &mut records,
        &mut text,
        &limits(2048),
    );
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].source_refs, full.source_refs[2..]);
    assert_eq!(records[1].metadata["excerpt_sequences"], json!([3]));
    assert_eq!(text.matches(f["primary"].as_str().unwrap()).count(), 1);
    assert_eq!(text.matches(f["additional"].as_str().unwrap()).count(), 1);
    assert!(!text.contains(f["reply"].as_str().unwrap()));
    assert!(text.contains("[C1 session"));
}
