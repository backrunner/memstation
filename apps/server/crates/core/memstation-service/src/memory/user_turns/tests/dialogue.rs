use super::*;

#[test]
fn a_preference_can_share_the_topic_of_an_adjacent_user_message() {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/choice_context.json"
    )))
    .unwrap();
    let mut failed = Vec::new();
    for case in cases {
        let query = case["query"].as_str().unwrap();
        let lead = case["context"].as_str().unwrap();
        let choice = case["choice"].as_str().unwrap();
        let change = case["change"].as_str().unwrap_or("");
        let record = ConversationRecord {
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: lead.to_owned(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: if change == "tool" {
                        MessageRole::Tool
                    } else {
                        MessageRole::Assistant
                    },
                    text: "Which one works for you?".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: choice.to_owned(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut segment = crate::build_conversation_segments(&record, "g", 2000, 1).remove(0);
        segment
            .metadata
            .insert("content_hash".into(), json!(segment.content_hash));
        if change != "no_revision" {
            segment
                .metadata
                .insert("source_conversation_revision".into(), json!(1));
        }
        if change == "speaker" {
            segment
                .metadata
                .insert("message_speakers".into(), json!({"3":2}));
        }
        let mut focus = exchange("");
        focus.content = segment.content;
        focus.metadata = segment.metadata;
        let mut docs: Vec<_> = (0..9)
            .map(|i| {
                let mut doc = exchange(&format!(
                    "{query} Note {i} in the catalogue lists the available options."
                ));
                doc.conversation_id = format!("plan-{i}");
                doc.id = format!("doc-{i}");
                doc.node_id = format!("node-{i}");
                doc.metadata.remove("message_speakers");
                doc
            })
            .collect();
        docs.push(focus);
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            query: query.into(),
            top_n: 8,
            include_segments: true,
            ..Default::default()
        };
        let opts = EvidenceOptions {
            max_estimated_tokens: 168,
            max_bytes: 672,
            ..Default::default()
        };
        let (text, views) = pack_supplemental_turns(
            &input,
            NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
            &docs,
            &[],
            "",
            &opts,
        );
        let both = text.contains(choice) && text.contains(lead);
        if both {
            let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
            let mut prior = docs.clone();
            prior
                .last_mut()
                .unwrap()
                .metadata
                .remove("assistant_turn_spans");
            let base = ExcerptPool::new(&input, day, &prior, prior.len());
            let next = ExcerptPool::new(&input, day, &docs, docs.len());
            for limit in [156, 168, 189, 218, 251, 288] {
                let opts = EvidenceOptions {
                    max_estimated_tokens: limit,
                    max_bytes: 4 * limit,
                    ..Default::default()
                };
                let empty = Selection::default();
                let (ordinary, _) = pack_turns(&base, &[], "", &opts, QuotePlan::Expand(&empty));
                let (enhanced, chosen) =
                    pack_turns(&next, &[], "", &opts, QuotePlan::Expand(&empty));
                if chosen.displacement.is_some() {
                    assert_eq!(
                        chosen.supplement_cost(enhanced.len(), enhanced.split_whitespace().count()),
                        estimate_evidence_tokens(&ordinary),
                        "{} at {limit}",
                        case["id"]
                    );
                }
            }
        }
        if both != case["keep"].as_bool().unwrap() {
            failed.push((
                case["id"].clone(),
                text.contains(lead),
                text.contains(choice),
            ));
        }
        assert!(text.contains("Note 0"));
        assert!(!text.contains("Which one works for you?"));
        assert!(estimate_evidence_tokens(&text) <= 168 && text.len() <= 672);
        assert!(
            views
                .iter()
                .all(|d| !d.metadata.contains_key("assistant_turn_spans"))
        );
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn a_split_follow_up_needs_its_own_visible_context_and_verified_roles() {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    let tests: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/choice_continuity.json"
    )))
    .unwrap();
    let mut wrong = Vec::new();
    let question = "Can you recommend materials for winter sketching?";
    let text = "I usually choose a wide waterproof brush for the thickest paper in my bag.";
    for case in tests {
        let id = case["id"].as_str().unwrap();
        let scene = if id == "scope_quoted" {
            "I read the title “Materials for winter sketching”."
        } else {
            "I buy my materials for winter sketching locally."
        };
        let mut record = ConversationRecord {
            conversation_id: "source".into(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: scene.into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: if id == "tool" {
                        MessageRole::Tool
                    } else {
                        MessageRole::Assistant
                    },
                    // Both inputs exceed the Worker cut. With two
                    // primary records, the longer words leave space
                    // only for the best match under the same byte cap.
                    text: if id.starts_with("presented_") && id != "presented_tight" {
                        "further information on the kit ".repeat(73)
                    } else {
                        "further information ".repeat(110)
                    },
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: text.into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        if id == "extra_turn" {
            record.messages.insert(1, UnifiedMessage::default());
        }
        let duplicate = matches!(id, "overlap_wins_rank" | "bad_duplicate");
        if duplicate {
            record.messages.push(UnifiedMessage {
                role: MessageRole::Assistant,
                text: "additional information ".repeat(115),
                ..Default::default()
            });
        }
        let mut segments = crate::build_conversation_segments(&record, "g", 2000, 1)
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                let mut d = exchange("");
                d.id = s.id;
                d.node_id = format!("node:{}", d.id);
                d.conversation_id = record.conversation_id.clone();
                d.metadata = s.metadata;
                d.content = s.content;
                d.metadata
                    .insert("source_conversation_revision".into(), json!(1));
                d.metadata.insert("segment_index".into(), json!(i));
                d.metadata
                    .insert("content_hash".into(), json!(s.content_hash));
                d
            })
            .collect::<Vec<_>>();
        assert_eq!(segments.len(), if duplicate { 4 } else { 3 });
        let mut extra = duplicate.then(|| segments.pop().unwrap());
        let mut lead = segments.remove(0);
        let mut response = segments.pop().unwrap();
        if id.starts_with("supplement_") {
            for d in segments.iter_mut().chain([&mut lead, &mut response]) {
                d.status = "active".into();
                d.node_id = format!("node:segment:{}", d.id);
                if id != "supplement_private" {
                    d.partition_id.clear();
                }
            }
        }
        match id {
            "supplement_obsolete" => lead.status = "archived".into(),
            "supplement_inactive_reply" => response.status = "archived".into(),
            "supplement_stale_bridge" => segments[0].status = "archived".into(),
            "supplement_custom_id" => {
                lead.id = "foreign".into();
                lead.node_id = "node:segment:foreign".into();
            }
            "supplement_missing_revision" => {
                response.metadata.remove("source_conversation_revision");
            }
            "bridge_missing" => segments.clear(),
            "middle_edited" => segments[0].content.push('!'),
            "bad_duplicate" => {
                extra.as_mut().unwrap().metadata.remove("overlap_prefix");
            }
            "not_same_seam" => {
                response.metadata.remove("overlap_prefix");
            }
            "false_role" => {
                segments[0].metadata.remove("assistant_turn_spans");
            }
            "speaker_in_middle" => {
                segments[0]
                    .metadata
                    .insert("message_speakers".into(), json!({"2":1}));
            }
            "clock_conflict" => {
                segments[0]
                    .metadata
                    .insert("message_times".into(), json!({"2":"2026-03-24T15:04:03Z"}));
            }
            "version_in_middle" => {
                segments[0]
                    .metadata
                    .insert("source_conversation_revision".into(), json!(12));
            }
            "borrowed_position" => {
                segments[0]
                    .metadata
                    .insert("segment_index".into(), json!(7));
            }
            "duplicate_bridge" => segments.push(segments[0].clone()),
            "presented_borrowed" => {
                segments[0]
                    .metadata
                    .insert("segment_index".into(), json!(10));
            }
            "untrusted_left" | "presented_broken" => {
                lead.metadata.remove("overlap_suffix");
            }
            "same_text_different_sequence" => {
                segments[0]
                    .metadata
                    .insert("start_sequence".into(), json!(0));
            }
            _ => {}
        }
        match id {
            "other_user" => lead.user_id = "other".into(),
            "other_workspace" => lead.workspace_id = "elsewhere".into(),
            "partition" => lead.partition_id = "hidden".into(),
            "generation" => lead.generation_id = "old".into(),
            "different_conversation" => lead.conversation_id = "another".into(),
            "revision" => {
                lead.metadata
                    .insert("source_conversation_revision".into(), json!(2));
            }
            "stale_context" => lead.content.push('!'),
            "missing_reply_boundary" => {
                response.metadata.remove("assistant_turn_spans");
            }
            "narrated_speaker" => {
                lead.metadata
                    .insert("message_speakers".into(), json!({"1":1}));
            }
            "blank_generation" => {
                lead.generation_id.clear();
                response.generation_id.clear();
            }
            "missing_source" => {
                lead.metadata.remove("source_conversation_revision");
                response.metadata.remove("source_conversation_revision");
            }
            _ => {}
        }
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            query: if id == "not_advice" {
                "When did I last buy materials for winter sketching?".into()
            } else {
                question.into()
            },
            top_n: 8,
            include_segments: true,
            ..Default::default()
        };
        let mut docs: Vec<_> = (0..10)
            .map(|i| {
                let mut doc = exchange(&format!(
                    "{question} Note {i} in the catalogue lists the available options."
                ));
                doc.conversation_id = format!("plan-{i}");
                doc.id = format!("doc-{i}");
                doc.node_id = format!("node-{i}");
                doc.metadata.remove("message_speakers");
                doc
            })
            .collect();
        docs.extend(extra);
        docs.push(response);
        docs.push(lead.clone());
        let overlap = id.starts_with("presented_").then(|| segments[0].clone());
        docs.extend(segments);
        let primary = if id == "no_context" || id.starts_with("supplement_") {
            Vec::new()
        } else {
            std::iter::once(lead).chain(overlap).collect()
        };
        let base = crate::memory::build_injection_system_prompt(&primary);
        let opts = EvidenceOptions {
            max_bytes: base.len() + 672,
            max_estimated_tokens: 168 + 2 * base.split_whitespace().count(),
            ..Default::default()
        };
        let (body, _) = pack_supplemental_turns(
            &input,
            NaiveDate::from_ymd_opt(2026, 4, 1).unwrap(),
            &docs,
            &primary,
            &base,
            &opts,
        );
        assert!(body.contains("Note 0"));
        assert!(!body.contains("further information"));
        if body.contains(text) != case["expect"].as_bool().unwrap() {
            wrong.push(case["id"].clone());
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}
