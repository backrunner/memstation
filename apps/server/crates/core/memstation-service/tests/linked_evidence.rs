use std::collections::HashMap;

use memstation_domain::{MemoryDocument, MemoryType, SearchInput, SourceRef};
use memstation_service::{MemoryEngine, SourceContextTurn};
use serde_json::{Value, json};

#[tokio::test]
async fn evidence_packet_rechecks_the_audience_before_rendering_any_record() {
    use memstation_domain::DomainError;
    use memstation_service::EvidenceOptions;
    use memstation_store::InMemoryStore;
    use std::sync::Arc;

    let data: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    let case = &data["workspace_packet"];
    let scope = SearchInput {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        generation_id: "generation".into(),
        include_segments: true,
        ..Default::default()
    };
    let record = MemoryDocument {
        id: "entry".into(),
        node_id: "node-entry".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        memory_type: MemoryType::Fact,
        content: case["visible"].as_str().unwrap().into(),
        status: "active".into(),
        ..Default::default()
    };
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let options = EvidenceOptions::default();
    let valid = engine
        .prepare_evidence(&scope, std::slice::from_ref(&record), &options)
        .await
        .unwrap();
    assert_eq!(json!(valid.memories.len()), case["accepted_records"]);
    assert!(valid.text.contains(&record.content));
    for altered in [
        "private",
        "stale",
        "pending",
        "reference",
        "workspace",
        "generation",
        "user",
    ] {
        let mut other = record.clone();
        other.content = case["restricted"].as_str().unwrap().into();
        other.id = "other".into();
        other.node_id = "node-other".into();
        match altered {
            "private" => other.partition_id = "private".into(),
            "stale" => other.status = "source_invalidated".into(),
            "pending" => other.status = "pending".into(),
            "reference" => other.source_refs.push(SourceRef {
                workspace_id: "foreign".into(),
                message_id: "old".into(),
                revision: 1,
                ..Default::default()
            }),
            "workspace" => other.workspace_id = "foreign".into(),
            "generation" => other.generation_id = "old".into(),
            "user" => other.user_id = "foreign".into(),
            _ => unreachable!(),
        }
        assert!(
            matches!(
                engine
                    .prepare_evidence(&scope, &[record.clone(), other], &options)
                    .await,
                Err(DomainError::AccessDenied)
            ),
            "{altered}"
        );
    }
}

#[test]
fn linked_turns_need_current_authorized_source_and_direct_support() {
    let data: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    let case = &data["linked_source"];
    let scope = SearchInput {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        generation_id: "generation".into(),
        query: case["query"].as_str().unwrap().into(),
        include_segments: true,
        ..Default::default()
    };
    let turns: Vec<_> = case["turns"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, t)| SourceContextTurn {
            conversation_id: "window".into(),
            sequence_num: i as i32 + 1,
            role: "user".into(),
            speaker: format!("participant-{}", i % 2),
            text: format!("user: {}", t.as_str().unwrap()),
            refs: vec![SourceRef {
                workspace_id: scope.workspace_id.clone(),
                message_id: format!("message-{i}"),
                revision: 2,
                ..Default::default()
            }],
            metadata: HashMap::from([("source_conversation_revision".into(), json!(5))]),
            ..Default::default()
        })
        .collect();
    let record = MemoryDocument {
        id: "derived".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        conversation_id: "window".into(),
        memory_type: MemoryType::Summary,
        content: "A day trip".into(),
        status: "active".into(),
        source_refs: turns.iter().flat_map(|t| t.refs.clone()).collect(),
        metadata: HashMap::from([("source_conversation_revision".into(), json!(5))]),
        ..Default::default()
    };
    let windows = HashMap::from([("window".into(), turns)]);
    let select = |input: &SearchInput, docs: &[MemoryDocument]| {
        MemoryEngine::linked_source_groups(input, docs, &windows)
            .map(|groups| groups.into_iter().flatten().collect::<Vec<_>>())
    };
    let one = std::slice::from_ref(&record);
    for spec in data["workspace_packet"]["restricted_projections"]
        .as_array()
        .unwrap()
    {
        let mut blocked: SearchInput = serde_json::from_value(spec.clone()).unwrap();
        blocked.user_id.clone_from(&scope.user_id);
        blocked.workspace_id.clone_from(&scope.workspace_id);
        blocked.generation_id.clone_from(&scope.generation_id);
        blocked.query.clone_from(&scope.query);
        assert!(select(&blocked, one).unwrap().is_empty(), "{spec}");
    }
    let mut anon = windows.clone();
    for turn in anon.get_mut("window").unwrap() {
        turn.speaker.clear();
    }
    let grouped = MemoryEngine::linked_source_groups(&scope, one, &anon).unwrap();
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].len(), anon["window"].len());
    let mut incomplete = record.clone();
    incomplete.source_refs.pop();
    assert!(
        MemoryEngine::linked_source_groups(&scope, &[incomplete], &anon)
            .unwrap()
            .is_empty()
    );
    for change in 0..7 {
        let mut malformed = windows.clone();
        let turn = &mut malformed.get_mut("window").unwrap()[3];
        match change {
            0 => turn.refs.clear(),
            1 => turn.refs[0].part_index = 2,
            2 => turn.refs.push(turn.refs[0].clone()),
            3 => turn.refs[0].revision = 0,
            4 => turn.role = "assistant".into(),
            5 => turn.refs[0].message_id = "message-1".into(),
            _ => turn.text.clear(),
        }
        assert!(
            MemoryEngine::linked_source_groups(&scope, one, &malformed).is_err(),
            "broken source projection {change}"
        );
    }
    let selected = select(&scope, one).unwrap();
    let positions: Vec<_> = selected
        .iter()
        .map(|d| &d.metadata["start_sequence"])
        .collect();
    assert_eq!(json!(positions), case["expected_positions"]);
    assert_eq!(selected[0].content, windows["window"][3].text);
    assert_eq!(selected[0].source_refs, windows["window"][3].refs);
    let mut shown = vec![record.clone()];
    shown.extend(selected);
    assert_eq!(
        json!(select(&scope, &shown).unwrap().len()),
        case["already_shown_results"]
    );
    // An optional original with identical attribution should not displace
    // other context. A different speaker or timestamp is new information.
    for change in ["none", "speaker", "clock"] {
        let mut projection = windows.clone();
        let parts = projection.get_mut("window").unwrap();
        parts[1].text = parts[3].text.clone();
        match change {
            "speaker" => parts[1].speaker = "host".into(),
            "clock" => {
                parts[1]
                    .metadata
                    .insert("event_time".into(), json!("2026-04-01T03:00:00Z"));
            }
            _ => {}
        }
        let new = MemoryEngine::linked_source_groups(&scope, &shown, &projection).unwrap();
        assert_eq!(
            json!(new.len()),
            case[if change == "none" {
                "duplicate_of_visible_turn"
            } else {
                "distinct_attribution"
            }]
        );
    }
    let unrelated = SearchInput {
        query: case["unrelated_query"].as_str().unwrap().into(),
        ..scope.clone()
    };
    assert!(select(&unrelated, one).unwrap().is_empty());
    let mut repeated = windows.clone();
    let messages = repeated.get_mut("window").unwrap();
    messages[1].text = "user: The aqueduct reopened on the scheduled date.".into();
    let novel = MemoryEngine::linked_source_groups(&scope, one, &repeated).unwrap();
    assert_eq!(
        novel.len(),
        1,
        "repeated query terms should not consume the whole window"
    );
    let separated = SearchInput {
        query: "aqueduct lunch".into(),
        ..scope.clone()
    };
    let groups = MemoryEngine::linked_source_groups(&separated, one, &repeated).unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0]
            .iter()
            .map(|doc| doc.metadata["start_sequence"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [2, 3, 4, 5]
    );
    let mut missing = record.clone();
    missing.source_refs.pop();
    assert!(select(&scope, &[missing]).unwrap().is_empty());
    for change in 0..9 {
        let mut d = record.clone();
        match change {
            0 => d.workspace_id = "foreign".into(),
            1 => d.user_id = "other".into(),
            2 => d.partition_id = "other-agent".into(),
            3 => d.generation_id = "stale".into(),
            4 => d.status = "deleted".into(),
            5 => d.source_refs[3].revision -= 1,
            6 => {
                d.metadata
                    .insert("source_conversation_revision".into(), json!(4));
            }
            7 => d.source_refs[3].workspace_id = "foreign".into(),
            _ => {
                d.source_refs.remove(3);
            }
        }
        let records = select(&scope, &[d]);
        assert!(records.is_err() || records.unwrap().is_empty(), "{change}");
    }
}

#[test]
fn a_match_cannot_orphan_a_later_turn_under_any_speaker_order() {
    let scope = SearchInput {
        user_id: "owner".into(),
        workspace_id: "space".into(),
        generation_id: "current".into(),
        query: "trailhead".into(),
        include_segments: true,
        ..Default::default()
    };
    for n in 2..=7 {
        // All placements of the direct match and all changes of speaker.
        // The other speaker has the same role, as in a shared discussion.
        for mask in 0..(1 << (n - 1)) {
            for hit in 0..n {
                let mut start = 0;
                let mut speaker = 0;
                let mut turns = Vec::new();
                let mut doc = MemoryDocument {
                    id: "summary".into(),
                    memory_type: MemoryType::Summary,
                    user_id: scope.user_id.clone(),
                    workspace_id: scope.workspace_id.clone(),
                    generation_id: scope.generation_id.clone(),
                    conversation_id: "thread".into(),
                    status: "active".into(),
                    metadata: HashMap::from([("source_conversation_revision".into(), json!(3))]),
                    ..Default::default()
                };
                for i in 0..n {
                    if i > 0 && mask & (1 << (i - 1)) != 0 {
                        speaker ^= 1;
                        if i <= hit {
                            start = i;
                        }
                    }
                    let reference = SourceRef {
                        workspace_id: scope.workspace_id.clone(),
                        revision: 1,
                        message_id: format!("turn-{i}"),
                        ..Default::default()
                    };
                    doc.source_refs.push(reference.clone());
                    turns.push(SourceContextTurn {
                        conversation_id: doc.conversation_id.clone(),
                        sequence_num: i + 1,
                        role: "user".into(),
                        speaker: format!("sender-{speaker}"),
                        text: if i == hit {
                            "user: The trailhead is on the left.".into()
                        } else {
                            format!("user: A later note, number {i}.")
                        },
                        refs: vec![reference],
                        metadata: doc.metadata.clone(),
                        ..Default::default()
                    });
                }
                let windows = HashMap::from([(doc.conversation_id.clone(), turns)]);
                let select = |doc: &MemoryDocument| {
                    MemoryEngine::linked_source_groups(&scope, std::slice::from_ref(doc), &windows)
                        .unwrap()
                };
                let groups = select(&doc);
                assert_eq!(groups.len(), 1);
                let refs: Vec<_> = groups[0]
                    .iter()
                    .flat_map(|d| d.source_refs.clone())
                    .collect();
                assert_eq!(refs, doc.source_refs[start as usize..]);
                doc.source_refs.pop();
                assert!(select(&doc).is_empty());
            }
        }
    }
}
