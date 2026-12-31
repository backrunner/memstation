//! Check the real summary and extraction requests at the generator boundary.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use memstation_domain::{
    ConversationRecord, DomainError, DomainResult, MemoryDocument, MemoryType, MessageRole,
    UnifiedMessage,
};
use memstation_service::{
    AnalysisInput, AnalysisService, MAX_MEMORY_LLM_INPUT_BYTES, MemoryLlmGenerator,
    MemoryLlmRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Fixture {
    fragment: String,
    target: String,
    oversized_repetitions: usize,
    leaf_messages: usize,
    message_bytes: usize,
    summary_bytes: usize,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/long_context.json"
    ))
    .unwrap()
}

fn conversation(texts: Vec<String>) -> ConversationRecord {
    ConversationRecord {
        user_id: "owner".into(),
        conversation_id: "log".into(),
        messages: texts
            .into_iter()
            .map(|text| UnifiedMessage {
                role: MessageRole::User,
                text,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

#[derive(Default)]
struct Probe {
    calls: Mutex<Vec<MemoryLlmRequest>>,
    large: bool,
    fail_merge: bool,
}

#[async_trait]
impl MemoryLlmGenerator for Probe {
    async fn generate(&self, req: &MemoryLlmRequest) -> DomainResult<Value> {
        self.calls.lock().unwrap().push(req.clone());
        if req.input_json.len() > MAX_MEMORY_LLM_INPUT_BYTES {
            return Err(DomainError::Validation("oversized request".into()));
        }
        let p: Value = serde_json::from_str(&req.input_json).unwrap();
        let f = fixture();
        if req.task.starts_with("analysis.") {
            for s in p["sources"].as_array().unwrap() {
                if s["text"].as_str().unwrap().contains(&f.target) {
                    return Ok(
                        json!({"facts":[{"key":"marker","category":"general","content":f.target,
                        "quotes":[{"source_id":s["id"],"text":f.target}],"importance":1.0,"decay_factor":1.0,"confidence":1.0}]}),
                    );
                }
            }
            return Ok(json!({}));
        }
        let label = if req.task == "summary.chunk" {
            p["chunk_index"].to_string()
        } else {
            assert_eq!(req.task, "summary.merge");
            if self.fail_merge {
                return Err(DomainError::Unavailable("merge failed".into()));
            }
            let group = p["chunk_summaries"].as_array().unwrap();
            assert!(group.len() >= 2);
            group
                .iter()
                .map(|s| s["summary"].as_str().unwrap().split_once('|').unwrap().0)
                .collect::<Vec<_>>()
                .join(",")
        };
        let fill = if self.large { f.summary_bytes } else { 0 };
        Ok(
            json!({"summary":format!("{label}|{}", "x".repeat(fill)), "topic_label":"topic","keywords":["term"],"importance":1.0,"decay_factor":1.0}),
        )
    }
}

#[tokio::test]
async fn oversized_message_keeps_every_utf8_byte_and_role() {
    let f = fixture();
    let body = f.fragment.repeat(f.oversized_repetitions);
    let mut conv = conversation(vec!["before".into(), body.clone(), "after".into()]);
    conv.messages[1].role = MessageRole::Assistant;
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation("owner", &conv)
        .await
        .unwrap();
    let calls = llm.calls.lock().unwrap();
    let mut pieces = String::new();
    let mut order = Vec::new();
    for (i, call) in calls.iter().take(result.chunk_count).enumerate() {
        assert_eq!(call.task, "summary.chunk");
        let p: Value = serde_json::from_str(&call.input_json).unwrap();
        assert_eq!(p["chunk_index"], i + 1);
        assert_eq!(p["total_chunks"], result.chunk_count);
        for s in p["sources"].as_array().unwrap() {
            order.push(s["sequence_num"].as_u64().unwrap());
            if s["sequence_num"] == 2 {
                assert_eq!(s["role"], "assistant");
                assert_eq!(s["id"], "msg-2");
                assert_eq!(s["context_only"], true);
                pieces.push_str(s["text"].as_str().unwrap());
            }
        }
    }
    assert!(order.is_sorted() && order.first() == Some(&1) && order.last() == Some(&3));
    assert_eq!(pieces, body.trim());
    assert!(result.chunk_count >= 4);
}

#[tokio::test]
async fn summary_tree_keeps_order_and_counts_original_chunks() {
    let f = fixture();
    let conv = conversation(vec!["d".repeat(f.message_bytes); f.leaf_messages]);
    let llm = Arc::new(Probe {
        large: true,
        ..Default::default()
    });
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation("owner", &conv)
        .await
        .unwrap();
    assert_eq!(result.chunk_count, f.leaf_messages);
    assert_eq!(
        result.summary.split_once('|').unwrap().0,
        (1..=f.leaf_messages)
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let calls = llm.calls.lock().unwrap();
    assert!(calls.len() > f.leaf_messages + 1 && calls.len() < 2 * f.leaf_messages);
}

#[tokio::test]
async fn extraction_cites_the_original_offset_after_a_split() {
    let f = fixture();
    let text = format!("{}{}", f.fragment.repeat(f.oversized_repetitions), f.target);
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .analyze_conversation(&AnalysisInput {
            conversation: conversation(vec![text.clone()]),
            ..Default::default()
        })
        .await
        .unwrap();
    let fact = result.fact.unwrap();
    let q = &fact.metadata["source_quotes"][0];
    assert_eq!(q["source_id"], "msg-1");
    assert_eq!(q["sequence_num"], 1);
    assert_eq!(q["start_byte"], text.len() - f.target.len());
    assert_eq!(q["end_byte"], text.len());
    let calls = llm.calls.lock().unwrap();
    assert!(calls.len() > 1);
    let mut rebuilt = String::new();
    for call in calls.iter() {
        let p: Value = serde_json::from_str(&call.input_json).unwrap();
        assert_eq!(p["evidence_source_ids"], json!(["msg-1"]));
        for s in p["sources"].as_array().unwrap() {
            rebuilt.push_str(s["text"].as_str().unwrap());
        }
    }
    assert_eq!(rebuilt, text);
}

#[tokio::test]
async fn oversized_static_prefix_never_calls_the_generator() {
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .analyze_conversation(&AnalysisInput {
            conversation: conversation(vec!["a".into()]),
            existing_facts: vec![MemoryDocument {
                memory_type: MemoryType::Fact,
                content: "x".repeat(MAX_MEMORY_LLM_INPUT_BYTES),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(DomainError::Validation(_))));
    assert!(llm.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_reduce_does_not_publish_a_partial_summary() {
    let f = fixture();
    let llm = Arc::new(Probe {
        large: true,
        fail_merge: true,
        ..Default::default()
    });
    let conv = conversation(vec!["x".repeat(f.message_bytes); f.leaf_messages]);
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation("owner", &conv)
        .await;
    assert!(matches!(result, Err(DomainError::Unavailable(_))));
}

#[tokio::test]
async fn summary_shares_the_session_clock_but_keeps_message_times() {
    let mut conv = conversation(vec!["x".repeat(2000); 20]);
    conv.created_at = "2025-09-11T02:00:00Z".parse().unwrap();
    conv.messages[4].source = Some(memstation_domain::MessageSource {
        occurred_at: "2025-09-12T11:00:00+08:00".into(),
        ..Default::default()
    });
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation("owner", &conv)
        .await
        .unwrap();
    assert_eq!(result.chunk_count, 3);
    let calls = llm.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    for c in &calls[..3] {
        let p: Value = serde_json::from_str(&c.input_json).unwrap();
        assert_eq!(p["session_time"], "2025-09-11T02:00:00+00:00");
        for src in p["sources"].as_array().unwrap() {
            if src["sequence_num"] == 5 {
                assert_eq!(src["occurred_at"], "2025-09-12T03:00:00+00:00");
            } else {
                assert!(src.get("occurred_at").is_none());
            }
        }
        assert!(c.instruction.contains("session_time"));
    }
}

#[tokio::test]
async fn escaped_text_alone_can_exceed_the_limit() {
    let mut text = String::from("begin");
    for _ in 0..950 {
        text.extend('\0'..='\u{1f}');
    }
    text.push_str("终点");
    assert!(text.len() < MAX_MEMORY_LLM_INPUT_BYTES);
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation("owner", &conversation(vec![text.clone()]))
        .await
        .unwrap();
    assert_eq!(result.chunk_count, 2);
    let calls = llm.calls.lock().unwrap();
    let joined: String = calls[..2]
        .iter()
        .map(|c| {
            serde_json::from_str::<Value>(&c.input_json).unwrap()["sources"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(joined, text);
}

#[tokio::test]
async fn a_large_fact_prefix_and_many_small_sources_share_the_json_limit() {
    let llm = Arc::new(Probe::default());
    let facts = vec![MemoryDocument {
        memory_type: MemoryType::Fact,
        content: "x".repeat(95_000),
        ..Default::default()
    }];
    let text = "Y\u{1}".repeat(400);
    let conv = conversation(vec![text.clone(); 34]);
    AnalysisService::new(llm.clone(), false)
        .analyze_conversation(&AnalysisInput {
            conversation: conv,
            existing_facts: facts,
            ..Default::default()
        })
        .await
        .unwrap();
    let calls = llm.calls.lock().unwrap();
    assert!(calls.len() > 1);
    let mut ids = Vec::new();
    for c in calls.iter() {
        let payload: Value = serde_json::from_str(&c.input_json).unwrap();
        assert_eq!(
            payload["existing_facts"][0]["content"]
                .as_str()
                .unwrap()
                .len(),
            95_000
        );
        for s in payload["sources"].as_array().unwrap() {
            assert_eq!(s["text"], text);
            ids.push(s["sequence_num"].as_u64().unwrap());
        }
    }
    assert_eq!(ids, (1..=34).collect::<Vec<_>>());
}

#[tokio::test]
async fn summary_requests_and_corrections_share_the_keyword_limit() {
    #[derive(Default)]
    struct Keywords(Mutex<Vec<MemoryLlmRequest>>);
    #[async_trait]
    impl MemoryLlmGenerator for Keywords {
        async fn generate(&self, req: &MemoryLlmRequest) -> DomainResult<Value> {
            self.0.lock().unwrap().push(req.clone());
            let n = if req.retry_correction.is_some() {
                24
            } else {
                25
            };
            Ok(
                json!({"summary":"notes","topic_label":"topic","keywords":(0..n).map(|i|format!("tag{i}")).collect::<Vec<_>>(),"importance":1.0,"decay_factor":1.0}),
            )
        }
    }
    let llm = Arc::new(Keywords::default());
    let result = AnalysisService::new(llm.clone(), false)
        .summarize_conversation(
            "owner",
            &conversation(vec!["a".repeat(12000), "b".repeat(12000)]),
        )
        .await
        .unwrap();
    assert_eq!(result.keywords.len(), 24);
    let calls = llm.0.lock().unwrap();
    assert_eq!(calls.len(), 6);
    for pair in calls.as_chunks::<2>().0 {
        assert_eq!(pair[0].input_json, pair[1].input_json);
        assert_eq!(pair[0].instruction, pair[1].instruction);
        assert!(pair[0].instruction.contains("24"));
        assert!(pair[0].retry_correction.is_none());
        assert!(pair[1].retry_correction.as_ref().unwrap().contains("24"));
    }
}

#[tokio::test]
async fn a_tiny_remainder_does_not_trigger_one_call_per_character() {
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .analyze_conversation(&AnalysisInput {
            existing_facts: vec![MemoryDocument {
                memory_type: MemoryType::Fact,
                content: "t".repeat(MAX_MEMORY_LLM_INPUT_BYTES - 512),
                ..Default::default()
            }],
            conversation: conversation(vec!["x".repeat(100_000)]),
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(DomainError::Validation(_))));
    assert!(llm.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_tiny_remainder_cannot_multiply_a_batch_of_short_messages() {
    let llm = Arc::new(Probe::default());
    let result = AnalysisService::new(llm.clone(), false)
        .analyze_conversation(&AnalysisInput {
            existing_facts: vec![MemoryDocument {
                memory_type: MemoryType::Fact,
                content: "t".repeat(MAX_MEMORY_LLM_INPUT_BYTES - 512),
                ..Default::default()
            }],
            conversation: conversation(vec!["x".repeat(120); 100]),
            ..Default::default()
        })
        .await;
    assert!(llm.calls.lock().unwrap().is_empty());
    assert!(matches!(result, Err(DomainError::Validation(_))));
}
