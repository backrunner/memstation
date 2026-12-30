use super::*;
use memstation_domain::{EventAcceptance, MessageSource, SourceRef};

#[test]
fn observed_statement_is_atomic_at_the_rendered_byte_boundary() {
    let data: Value = serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    let rows: Vec<_> = data["linked_statement"]["turns"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, t)| MemoryDocument {
            id: format!("confidential-{i}"),
            content: t[1].as_str().unwrap().into(),
            memory_type: MemoryType::Segment,
            ..Default::default()
        })
        .collect();
    let baseline = pack_pipeline_context_evidence(&rows[3..], usize::MAX);
    let mut all = baseline.clone();
    append_pipeline_context_evidence(&mut all, &rows[..3], usize::MAX);
    assert_eq!(all.1.len(), 4);
    let mut short = baseline.clone();
    append_pipeline_context_groups(&mut short, [&rows[..3]], all.0.len() - 1);
    assert_eq!(short, baseline);
    let mut repeated = baseline;
    append_pipeline_context_groups(&mut repeated, [&rows[..3], &rows[..3]], all.0.len());
    assert_eq!(repeated, all);
    assert!(!all.0.contains("confidential"));
    assert_eq!(all.2["S4"], rows[2].id);
}

#[test]
fn observed_followup_queries_are_strict_and_bounded() {
    for bad in [
        json!(null),
        json!({}),
        json!({"queries":[0]}),
        json!({"queries":[" "]}),
        json!({"queries":["x"," x "]}),
        json!({"queries":["x","y","z"]}),
        json!({"queries":[],"workspace_id":"spoofed"}),
    ] {
        assert!(parse_followup_queries(&bad.to_string()).is_err());
    }
    assert!(
        parse_followup_queries(r#"{"queries":[]}"#)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        parse_followup_queries(r#"{"queries":["  first ","second"]}"#).unwrap(),
        ["first", "second"]
    );
}

fn fixture() -> (History, Vec<PipelineSession>) {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/eval/testdata/observed_history.json");
    let sample = daily_chat::load(&std::fs::read(&file).unwrap(), "", 0)
        .unwrap()
        .remove(0);
    let history = History {
        scope: Scope {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            agent_id: "agent".into(),
        },
        integration: Integration {
            id: "integration".into(),
            external_space_id: "external".into(),
            ..Default::default()
        },
        input_sha256: "private".into(),
    };
    (history, sample.sessions)
}

#[test]
fn observed_import_is_opaque_and_preserves_roles_offsets_and_delivery() {
    let (history, mut sessions) = fixture();
    let batches = history.batches(0, &sessions[0]).unwrap();
    let encoded = serde_json::to_string(&batches).unwrap();
    for hidden in [
        "private-",
        "synthetic-sample",
        "开门时间是几点",
        "09:00",
        "evidence",
        "category",
    ] {
        assert!(!encoded.contains(hidden));
    }
    let b = &batches[0];
    assert_eq!(b.integration_id, history.integration.id);
    assert_eq!(b.workspace_id, history.scope.workspace_id);
    assert_eq!(b.events[1].occurred_at, "2026-02-01T00:15:00+08:00");
    assert_eq!(b.events[1].speaker.as_ref().unwrap().kind, "bot");
    assert_eq!(b.events[1].delivery_status, "confirmed");
    assert!(!b.events[1].delivery_receipt.is_empty());
    assert!(b.events[0].delivery_receipt.is_empty());
    assert_ne!(b.events[0].event_id, b.events[2].event_id);
    assert_eq!(b.events[0].speaker, b.events[2].speaker);
    let other = history.batches(1, &sessions[1]).unwrap();
    assert_ne!(b.thread_id, other[0].thread_id);
    assert_eq!(b.events[0].speaker, other[0].events[0].speaker);
    sessions[0].turns[0].role = "system".into();
    assert!(history.batches(0, &sessions[0]).is_err());
}

#[test]
fn observed_history_splits_before_wire_count_and_utf8_limits() {
    let (history, mut sessions) = fixture();
    let s = &mut sessions[0];
    let mut t = s.turns[0].clone();
    s.turns = vec![t.clone(); 201];
    let batches = history.batches(0, s).unwrap();
    assert_eq!(
        batches.iter().map(|b| b.events.len()).collect::<Vec<_>>(),
        [100, 100, 1]
    );
    assert!(batches.iter().all(|b| b.thread_id == batches[0].thread_id));
    assert_ne!(batch_key(&batches[0], 0), batch_key(&batches[1], 1));
    for text in ["中".repeat(21845), "\u{001f}".repeat(65536)] {
        t.rendered_text = text;
        s.turns = vec![t.clone(); 17];
        let b = history.batches(0, s).unwrap();
        assert!(b.len() > 1);
        assert!(
            b.iter()
                .all(|part| serde_json::to_vec(part).unwrap().len() <= 2 << 20)
        );
        assert_eq!(b.iter().map(|p| p.events.len()).sum::<usize>(), 17);
    }
    s.turns[0].rendered_text.push('a');
    assert!(history.batches(0, s).is_err());
}

#[test]
fn observed_rejects_gaps_wrong_windows_and_repeated_sources() {
    let (history, sessions) = fixture();
    let b = history.batches(0, &sessions[0]).unwrap().remove(0);
    let receipt = IngestionReceipt {
        id: "r".into(),
        workspace_id: b.workspace_id.clone(),
        stream_id: "stream".into(),
        status: "accepted".into(),
        accepted_sequence: 3,
        events: b
            .events
            .iter()
            .enumerate()
            .map(|(i, e)| EventAcceptance {
                conversation_id: if i < 2 { "a" } else { "b" }.into(),
                event_id: e.event_id.clone(),
                message_id: i.to_string(),
                status: "accepted".into(),
                sequence: i as i64 + 1,
            })
            .collect(),
        ..Default::default()
    };
    let accept = |r| {
        let mut stage = PipelineStage {
            workspace_id: b.workspace_id.clone(),
            ..Default::default()
        };
        proof::accept(&b, r, &mut stage, &mut Vec::new()).map(|_| stage.window_ids)
    };
    assert_eq!(accept(receipt.clone()).unwrap(), ["a", "b"]);
    for kind in 0..7 {
        let mut r = receipt.clone();
        match kind {
            0 => r.events[1].sequence = 3,
            1 => r.events[1].message_id = "0".into(),
            2 => r.events[2].conversation_id.clear(),
            3 => r.events[0].conversation_id = "b".into(),
            4 => r.workspace_id = "other".into(),
            5 => r.dead_letter = true,
            _ => r.events.truncate(2),
        }
        assert!(accept(r).is_err());
    }
}

#[tokio::test]
async fn observed_only_rendered_exact_segments_get_credit_including_overlap() {
    let (history, sessions) = fixture();
    let session = &sessions[0];
    let mut conv = ConversationRecord {
        conversation_id: "w".into(),
        workspace_id: history.scope.workspace_id.clone(),
        user_id: history.scope.user_id.clone(),
        agent_id: history.scope.agent_id.clone(),
        revision: 4,
        summary_status: "skipped".into(),
        analysis_status: "deferred".into(),
        finalize_status: "ended".into(),
        ..Default::default()
    };
    let mut accepted = Vec::new();
    for (i, t) in session.turns.iter().enumerate() {
        accepted.push(EventAcceptance {
            sequence: i as i64 + 1,
            message_id: i.to_string(),
            conversation_id: "w".into(),
            ..Default::default()
        });
        conv.messages.push(UnifiedMessage {
            role: if i == 1 {
                MessageRole::Assistant
            } else {
                MessageRole::User
            },
            text: t.rendered_text.clone(),
            source: Some(MessageSource {
                message_id: i.to_string(),
                speaker_actor_id: t.speaker.clone(),
                occurred_at: session.at.to_rfc3339(),
            }),
            ..Default::default()
        });
    }
    let snapshot = MemorySourceSnapshot {
        workspace_id: conv.workspace_id.clone(),
        user_id: conv.user_id.clone(),
        conversation_id: "w".into(),
        messages: conv.messages.clone(),
        message_count: 3,
        source_hash: "hash".into(),
        content_status: "active".into(),
        ..Default::default()
    };
    let stage = PipelineStage {
        generation_id: "g".into(),
        ..Default::default()
    };
    let expected = proof::Expected {
        window: "w",
        scope: &history.scope,
        stage: &stage,
        session,
        accepted: &accepted,
    };
    let mut view = proof::View {
        conversation_id: "w".into(),
        generation_id: "g".into(),
        documents: memstation_service::build_conversation_segments(&conv, "g", 256, 1)
            .into_iter()
            .map(|s| MemoryDocument {
                id: s.id.clone(),
                node_id: s.id,
                content: s.content,
                user_id: conv.user_id.clone(),
                workspace_id: conv.workspace_id.clone(),
                generation_id: "g".into(),
                conversation_id: "w".into(),
                memory_type: MemoryType::Segment,
                status: "active".into(),
                metadata: {
                    let mut meta = s.metadata;
                    meta.insert("source_conversation_revision".into(), json!(conv.revision));
                    meta
                },
                source_refs: (s.start_sequence..=s.end_sequence)
                    .map(|n| SourceRef {
                        workspace_id: conv.workspace_id.clone(),
                        message_id: (n - 1).to_string(),
                        revision: 1,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect(),
    };
    let mut derived = view.documents[0].clone();
    derived.id = "derived-record".into();
    derived.node_id = "node:derived-record".into();
    derived.memory_type = MemoryType::Fact;
    derived.content = "The user asked about workshop hours.".into();
    derived.metadata = HashMap::from([(
        "source_quotes".into(),
        json!([{
            "sequence_num": 1, "text":session.turns[0].rendered_text
        }]),
    )]);
    derived
        .metadata
        .insert("source_conversation_revision".into(), json!(conv.revision));
    view.documents.push(derived.clone());
    for rev in [None, Some(json!(conv.revision - 1)), Some(json!("4"))] {
        let meta = &mut view.documents.last_mut().unwrap().metadata;
        meta.remove("source_conversation_revision");
        if let Some(v) = rev {
            meta.insert("source_conversation_revision".into(), v);
        }
        assert!(
            expected
                .verify(&conv, &snapshot, &view, &mut Sources::default())
                .is_err()
        );
    }
    *view.documents.last_mut().unwrap() = derived.clone();
    let mut verified = Sources {
        generation: "g".into(),
        ..Default::default()
    };
    expected
        .verify(&conv, &snapshot, &view, &mut verified)
        .unwrap();
    verified.check(&history.scope, &view.documents).unwrap();
    // A profile belongs to the principal, outside the indexing generation.
    // Even if it carries a citation it cannot open a source window.
    let mut profile = derived.clone();
    profile.memory_type = MemoryType::KeyMemory;
    profile.id = "profile".into();
    profile.node_id = "profile-node".into();
    profile.generation_id.clear();
    profile.content = "An authorized profile field".into();
    let (_, only_profile, _) = verified
        .evidence(&history.scope, std::slice::from_ref(&profile), 8192, 1)
        .await
        .unwrap()
        .finish(&verified, &history.scope, "workshop")
        .unwrap();
    assert_eq!(only_profile, [profile.clone()]);
    let (_, with_profile, _) = verified
        .evidence(&history.scope, &[profile.clone(), derived.clone()], 8192, 1)
        .await
        .unwrap()
        .finish(&verified, &history.scope, "")
        .unwrap();
    assert_eq!(
        verified.rendered_refs(&with_profile),
        ["private-turn-a", "private-turn-b"]
    );
    profile.user_id = "another-account".into();
    assert!(
        verified
            .evidence(&history.scope, &[profile], 8192, 1)
            .await
            .is_err()
    );
    assert_eq!(
        verified.rendered_refs(&view.documents),
        ["private-turn-a", "private-turn-b", "private-turn-c"]
    );
    let mut summary = view.documents[0].clone();
    summary.memory_type = MemoryType::Summary;
    assert!(verified.rendered_refs(&[summary]).is_empty());
    #[derive(Deserialize)]
    struct Case {
        radius: usize,
        rendered: Vec<String>,
        one_byte_short: Vec<String>,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/observed_neighbors.json"
    )))
    .unwrap();
    for case in cases {
        let one = std::slice::from_ref(&derived);
        let (body, selected, ids) = verified
            .evidence(&history.scope, one, 8192, case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert_eq!(verified.rendered_refs(&selected), case.rendered);
        assert_eq!(ids.len(), case.rendered.len() + 1);
        assert!(!body.contains("private-") && !body.contains("derived-record"));
        assert_eq!(body.contains("工作坊九点开门"), case.radius > 0);
        // The reader's opaque labels and the gateway's system prompt have
        // different sizes. Admission must charge the actual final rendering.
        let tight = verified
            .evidence(&history.scope, one, body.len(), case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert_eq!(tight.0, body);
        assert_eq!(tight.2, ids);
        let followup = verified
            .evidence_with_followup(
                &history.scope,
                &[],
                EvidenceDraft::new(Default::default(), body.len(), case.radius),
                &[vec![derived.clone()]],
            )
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert_eq!(followup.0, body);
        assert_eq!(followup.2, ids);
        let (short, shorter, _) = verified
            .evidence(&history.scope, one, body.len() - 1, case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert!(short.len() < body.len());
        assert_eq!(verified.rendered_refs(&shorter), case.one_byte_short);
        // The retrieved segment already contains these turns. Do not spend the
        // reader's budget on another copy of the same source.
        let (text, pack, _) = verified
            .evidence(&history.scope, &view.documents, 8192, case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        let adjacent_copies = view
            .documents
            .iter()
            .filter(|d| {
                d.memory_type == MemoryType::Segment && d.content.contains("工作坊九点开门")
            })
            .count();
        assert_eq!(adjacent_copies, 2);
        assert_eq!(text.matches("工作坊九点开门").count(), adjacent_copies);
        assert_eq!(pack.len(), view.documents.len());
        let lone = &view.documents[..1];
        let (body, _, _) = verified
            .evidence(&history.scope, lone, 8192, case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert_eq!(body.matches("工作坊九点开门").count(), 1);
        assert_eq!(verified.rendered_refs(&pack).len(), 3);
        let (text, pack, _) = verified
            .evidence(&history.scope, one, 82, case.radius)
            .await
            .unwrap()
            .finish(&verified, &history.scope, "")
            .unwrap();
        assert!(text.len() <= 82);
        assert!(verified.rendered_refs(&pack).is_empty());
    }
    assert!(
        verified
            .evidence(&history.scope, std::slice::from_ref(&derived), 8192, 3)
            .await
            .is_err()
    );
    let source = &mut verified.windows.get_mut("w").unwrap()[0].refs[0];
    let workspace = std::mem::replace(&mut source.workspace_id, "other-workspace".into());
    assert!(
        verified
            .evidence(&history.scope, std::slice::from_ref(&derived), 8192, 1)
            .await
            .is_err()
    );
    verified.windows.get_mut("w").unwrap()[0].refs[0].workspace_id = workspace;
    let mut forged = derived.clone();
    forged
        .metadata
        .insert("source_quotes".into(), json!([{"sequence_num":3}]));
    assert!(
        verified
            .evidence(&history.scope, &[forged], 8192, 1)
            .await
            .is_err()
    );
    let mut other = history.scope.clone();
    other.workspace_id = "elsewhere".into();
    assert!(
        verified
            .evidence(&other, &[derived], 8192, 1)
            .await
            .is_err()
    );
    let mut candidate = view.documents[0].clone();
    candidate.partition_id = "hidden".into();
    assert!(verified.check(&history.scope, &[candidate]).is_err());
    view.documents[0].source_refs.pop();
    assert!(verified.check(&history.scope, &view.documents).is_err());
    assert!(
        expected
            .verify(&conv, &snapshot, &view, &mut Sources::default())
            .is_err()
    );
    view.documents.clear();
    assert!(
        expected
            .verify(&conv, &snapshot, &view, &mut Sources::default())
            .is_err()
    );
}
