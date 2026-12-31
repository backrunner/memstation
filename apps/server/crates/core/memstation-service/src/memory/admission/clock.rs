use super::*;
use crate::memory::admission::anchors::segment;
use memstation_store::InMemoryStore;
use serde_json::{Value, json};
use std::sync::Arc;

fn fixture() -> Value {
    let data: Value = serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    data["shared_clock"].clone()
}

fn source() -> MemoryDocument {
    let f = fixture();
    let mut doc = segment(
        "clock-source",
        &[
            f["body"].clone(),
            json!("A reply."),
            json!("A change."),
            json!("Another event."),
        ],
    );
    doc.metadata.insert(
        "message_times".into(),
        json!({"1":f["time"],"2":f["time"],"3":f["time"],"4":f["same_instant"]}),
    );
    doc.metadata
        .insert("message_speakers".into(), json!({"1":1,"2":2,"3":3,"4":1}));
    doc.metadata
        .insert("session_started_at".into(), f["session"].clone());
    doc
}

async fn rendered(doc: MemoryDocument) -> String {
    let query = SearchInput {
        user_id: doc.user_id.clone(),
        workspace_id: doc.workspace_id.clone(),
        generation_id: doc.generation_id.clone(),
        query: "event".into(),
        include_segments: true,
        ..Default::default()
    };
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let (records, text) = engine
        .pack_injection(
            &query,
            engine.now().date_naive(),
            vec![doc.clone()],
            vec![doc.clone()],
            2048,
            true,
        )
        .await
        .unwrap();
    assert_eq!(records, vec![doc.clone()]);
    assert!(text.contains(&doc.content));
    for label in [
        "#1 speaker C1-P1",
        "#2 speaker C1-P2",
        "#3 speaker C1-P3",
        "#4 speaker C1-P1",
    ] {
        assert!(text.contains(label))
    }
    text
}

#[tokio::test]
async fn repeated_clocks_keep_all_speakers_and_preserve_local_offsets() {
    let text = rendered(source()).await;
    assert!(text.contains(fixture()["label"].as_str().unwrap()));
    assert!(text.contains("#4=2025-01-04 Sat 00:12:13+00:00"));
    assert!(!text.contains("#3=2025-01-04"));
}

#[tokio::test]
async fn invalid_or_missing_times_cannot_bridge_a_gap() {
    for value in [Value::Null, json!("unknown")] {
        let mut doc = source();
        doc.metadata.get_mut("message_times").unwrap()["2"] = value;
        let text = rendered(doc).await;
        assert!(text.contains("#1=2025-01-04") && text.contains("#3=2025-01-04"));
        assert!(!text.contains("#1-3="));
        assert!(text.contains("session 2025-01-01"));
    }
}

#[tokio::test]
async fn different_subseconds_never_share_a_range() {
    let mut doc = source();
    doc.metadata.get_mut("message_times").unwrap()["2"] = json!("2025-01-04T08:12:13.250+08:00");
    let text = rendered(doc).await;
    assert!(
        text.contains("#1=2025-01-04")
            && text.contains("#2=2025-01-04")
            && text.contains("#3=2025-01-04")
    );
}

#[test]
fn clock_layout_keeps_the_budget_reservation_and_the_entire_suffix() {
    use crate::memory::evidence::{MEMORY_FOOTER, compact_clocks};

    let docs = [source()];
    for evidence in [false, true] {
        let reserved = if evidence {
            build_evidence_system_prompt(&docs)
        } else {
            build_injection_system_prompt(&docs)
        };
        let f = fixture();
        let stamp = "2025-01-04 Sat 08:12:13+08:00";
        let label = f["label"].as_str().unwrap();
        // Literal header syntax in a user turn and the optional suffix must
        // never be parsed, renumbered or changed by final rendering.
        let suffix = format!("\n#2={stamp} {label} {}", docs[0].content);
        let extra = reserved.strip_suffix(MEMORY_FOOTER).unwrap();
        let original = format!("{extra}{suffix}{MEMORY_FOOTER}");
        let mut text = original.clone();
        compact_clocks(&docs, &mut text, evidence);
        assert!(text.len() < original.len());
        assert!(estimate_evidence_tokens(&text) <= estimate_evidence_tokens(&original));
        let expanded = (1..=3)
            .map(|n| format!("#{n}={stamp} #{n} speaker C1-P{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let grouped = format!("{label} #1 speaker C1-P1 #2 speaker C1-P2 #3 speaker C1-P3");
        assert_eq!(text.replacen(&grouped, &expanded, 1), original);
        let snapshot = text.clone();
        compact_clocks(&docs, &mut text, evidence);
        assert_eq!(text, snapshot);
        let mut different = format!("prefix {original}");
        compact_clocks(&docs, &mut different, evidence);
        assert_eq!(different, format!("prefix {original}"));
    }
}

#[test]
fn missing_position_keeps_session_and_separate_times() {
    let mut doc = source();
    doc.metadata
        .get_mut("message_times")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("2");
    doc.metadata
        .get_mut("message_speakers")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("2");
    let records = [doc];
    let mut text = build_injection_system_prompt(&records);
    let old = text.clone();
    crate::memory::evidence::compact_clocks(&records, &mut text, false);
    assert_eq!(text, old);
    assert!(text.contains("session 2025-01-01") && text.contains("#3=2025-01-04"));
}
